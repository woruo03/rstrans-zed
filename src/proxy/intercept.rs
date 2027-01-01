//! Hover and diagnostic interception/translation logic for `rstrans-lsp proxy`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use dashmap::DashMap;
use rstrans_cache::TranslationCache;
use rstrans_engine::TranslationEngine;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigPaths, ZedConfig, load_config_from_paths};
use crate::features::{
    fix_cjk_markdown_emphasis, format_hover_markdown, has_backslash_hard_break, is_closing_fence,
    normalize_cjk_translation_punctuation, opening_fence, ordered_list_prefix_len,
    skip_backtick_run_or_span, skip_inline_code_span, skip_markdown_link_dest,
    split_doxygen_tag_prefix, split_heading_prefix, split_lines_all_eols, standard_batch_request,
    strip_blockquote_markers, strip_n_blockquote_markers,
};

/// Maximum number of document URIs tracked concurrently for diagnostic restoration/cancellation.
const MAX_TRACKED_DIAG_URIS: usize = 512;
/// Maximum number of in-flight hover requests tracked concurrently for cancellation.
const MAX_PENDING_HOVERS: usize = 256;

/// Compact typed key for JSON-RPC `id` (`number` or `string`), avoiding heap allocation
/// for the common numeric ID case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum RpcId {
    /// Signed 64-bit JSON-RPC numeric ID.
    Num(i64),
    /// String JSON-RPC ID.
    Str(String),
}

impl RpcId {
    /// Parse a JSON-RPC `id` value into an [`RpcId`].
    pub(super) fn from_json(id: &Value) -> Option<Self> {
        match id {
            Value::Number(n) => n.as_i64().map(Self::Num),
            Value::String(s) => Some(Self::Str(s.clone())),
            _ => None,
        }
    }
}

/// Zero-based LSP range tuple `(start_line, start_char, end_line, end_char)`.
type DiagRange = (u32, u32, u32, u32);

/// Span + message mapping stored per document URI for zero-allocation Quick Fix restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagRestoreEntry {
    /// Zero-based LSP range tuple `(start_line, start_char, end_line, end_char)`.
    range: DiagRange,
    /// Bilingual diagnostic message emitted to the editor in phase 2.
    translated_message: String,
    /// Original backend diagnostic message restored on `textDocument/codeAction`.
    original_message: String,
}

/// Bounded per-URI diagnostic state combining generation counter, cancellation token, LRU sequence,
/// and Quick Fix restore entries in a single map entry.
#[derive(Debug)]
struct DiagUriState {
    generation: u64,
    seq: u64,
    cancel: CancellationToken,
    originals: Vec<DiagRestoreEntry>,
}

impl DiagUriState {
    /// Bump generation, update LRU sequence, clear restore entries, and replace the
    /// cancellation token in place, returning `(new_generation, previous_cancel)`.
    fn advance(&mut self, seq: u64, cancel: CancellationToken) -> (u64, CancellationToken) {
        self.generation = self.generation.saturating_add(1);
        self.seq = seq;
        self.originals.clear();
        let old_cancel = std::mem::replace(&mut self.cancel, cancel);
        (self.generation, old_cancel)
    }
}

/// Controls whether `clangd` signature headings (`### function ...`) are kept verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClangdHeadingMode {
    Translate,
    KeepVerbatim,
}

impl From<bool> for ClangdHeadingMode {
    fn from(keep_verbatim: bool) -> Self {
        if keep_verbatim {
            Self::KeepVerbatim
        } else {
            Self::Translate
        }
    }
}

/// Whether a prose paragraph contains masked Markdown links/symbols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkPresence {
    None,
    Present,
}

/// Context in which an active fenced code block was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FenceContext {
    TopLevel,
    Blockquote(usize),
}

/// Masked inline Markdown link or HTML `<code>` span restored verbatim after translation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MaskedLink {
    /// Prose link `[label](url)` masked as ``[label](`LNK{i}`)`` so `label` is translated.
    /// Stores the original `label` as a fallback if MT drops the text inside `[]`.
    Target { label: String, target: String },
    /// Pure code-symbol link ``[`Send`](url)``, compound code/link expression, or inline
    /// `<code>...</code>` masked as a single `` `SYM{i}` `` token to keep HTML `notranslate`
    /// spans minimal and prevent MT from splitting or scrambling Rustdoc symbols.
    Full(String),
}

/// Structured Markdown block used to preserve code blocks, signatures, and links verbatim
/// while unwrapping and batch-translating natural-language prose paragraphs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HoverSegment {
    /// Code blocks, horizontal rules, clangd signature headings, and reference link definitions.
    Verbatim(String),
    /// Translatable prose paragraph, heading, list item, or blockquote.
    Prose {
        /// Structural Markdown prefix (e.g. `## `, `- `, `1. `, `> `) kept verbatim.
        prefix: String,
        /// Sentence-level (or whole-paragraph when short) masked chunks sent in one batch.
        sentences: Vec<String>,
        /// Original Markdown link targets or full symbol spans restored verbatim after translation.
        link_targets: Vec<MaskedLink>,
    },
}

struct PreparedDiagnostics {
    uri: String,
    generation: u64,
    uri_cancel: CancellationToken,
    notification: Value,
    indices: Vec<usize>,
    messages: Vec<String>,
}

/// Shared state for proxy interception (event-driven hot-reloaded config, pending hover
/// cancellations, and bounded per-URI diagnostic state).
pub struct ProxyInterceptor {
    engine: TranslationEngine,
    cache: Option<TranslationCache>,
    config: RwLock<Arc<ZedConfig>>,
    config_paths: RwLock<Option<ConfigPaths>>,
    shutdown: RwLock<CancellationToken>,
    hover_seq: AtomicU64,
    diag_seq: AtomicU64,
    initialized_seen: AtomicBool,
    hover_cancels: DashMap<RpcId, (u64, CancellationToken)>,
    diag_states: DashMap<String, DiagUriState>,
    diag_commit_lock: AsyncMutex<()>,
}

impl fmt::Debug for ProxyInterceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyInterceptor")
            .field("has_cache", &self.cache.is_some())
            .field(
                "initialized_seen",
                &self.initialized_seen.load(Ordering::Relaxed),
            )
            .field("pending_hovers", &self.hover_cancels.len())
            .field("tracked_diag_uris", &self.diag_states.len())
            .finish_non_exhaustive()
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ProxyInterceptor>();
};

impl ProxyInterceptor {
    fn init(engine: TranslationEngine, config: ZedConfig, paths: Option<ConfigPaths>) -> Self {
        Self {
            engine,
            cache: None,
            config: RwLock::new(Arc::new(config)),
            config_paths: RwLock::new(paths),
            shutdown: RwLock::new(CancellationToken::new()),
            hover_seq: AtomicU64::new(1),
            diag_seq: AtomicU64::new(1),
            initialized_seen: AtomicBool::new(false),
            hover_cancels: DashMap::new(),
            diag_states: DashMap::new(),
            diag_commit_lock: AsyncMutex::new(()),
        }
    }

    /// Create a new interceptor backed by the shared translation engine and config.
    pub fn new(engine: TranslationEngine, config: ZedConfig) -> Self {
        Self::init(engine, config, None)
    }

    /// Create an interceptor bound to explicit `ConfigPaths` for event-driven hot-reload on
    /// `initialize` and `workspace/didChangeConfiguration`.
    pub(super) fn with_config_paths(
        engine: TranslationEngine,
        config: ZedConfig,
        paths: ConfigPaths,
    ) -> Self {
        Self::init(engine, config, Some(paths))
    }

    /// Build an interceptor for unit tests using an in-memory cache and optional `ConfigPaths`.
    #[cfg(test)]
    pub(super) fn test_with_config(cfg: ZedConfig, paths: Option<ConfigPaths>) -> Self {
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache = crate::test_support::make_test_cache(rt_cfg.cache.clone());
        let engine = TranslationEngine::new(
            rt_cfg,
            Arc::new(crate::store::CacheStoreAdapter::new(cache)),
        );
        Self::init(engine, cfg, paths)
    }

    /// Attach the shared [`TranslationCache`] so hot-reloads immediately update cache limits/TTL.
    #[must_use]
    pub(super) fn with_cache(mut self, cache: TranslationCache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Install a fresh proxy-wide shutdown token for a `run_proxy_io` session.
    ///
    /// # Panics
    /// Panics if the internal shutdown token lock is poisoned.
    pub(super) fn set_shutdown_token(&self, token: CancellationToken) {
        *self.shutdown.write().expect("shutdown token lock poisoned") = token;
    }

    /// Derive a child token linked to the active proxy-wide shutdown token.
    fn child_shutdown_token(&self) -> CancellationToken {
        self.shutdown
            .read()
            .expect("shutdown token lock poisoned")
            .child_token()
    }

    /// Return whether an LSP `initialize` frame has already been observed.
    pub(super) fn is_initialized(&self) -> bool {
        self.initialized_seen.load(Ordering::Relaxed)
    }

    /// Record that an LSP `initialize` frame has been observed.
    pub(super) fn mark_initialized(&self) {
        self.initialized_seen.store(true, Ordering::Relaxed);
    }

    /// Return whether any hover requests are currently tracked for cancellation/translation.
    pub(super) fn has_pending_hovers(&self) -> bool {
        !self.hover_cancels.is_empty()
    }

    /// Return whether any document URIs currently hold diagnostic tracking state.
    pub(super) fn has_tracked_diagnostics(&self) -> bool {
        !self.diag_states.is_empty()
    }

    /// Look up the sequence number and cancellation token for a tracked hover request ID.
    pub(super) fn lookup_hover(&self, id: &RpcId) -> Option<(u64, CancellationToken)> {
        self.hover_cancels.get(id).map(|entry| {
            let (seq, tok) = entry.value();
            (*seq, tok.clone())
        })
    }

    #[cfg(test)]
    pub(super) fn has_hover(&self, id: &RpcId) -> bool {
        self.hover_cancels.contains_key(id)
    }

    #[cfg(test)]
    pub(super) fn hover_token(&self, id: &RpcId) -> Option<CancellationToken> {
        self.hover_cancels
            .get(id)
            .map(|entry| entry.value().1.clone())
    }

    #[cfg(test)]
    pub(super) fn has_diag_uri(&self, uri: &str) -> bool {
        self.diag_states.contains_key(uri)
    }

    #[cfg(test)]
    pub(super) fn diag_state_summary(&self, uri: &str) -> Option<(u64, usize)> {
        self.diag_states
            .get(uri)
            .map(|state| (state.generation, state.originals.len()))
    }

    #[cfg(test)]
    pub(super) fn seed_diag_state_for_test(
        &self,
        uri: &str,
        generation: u64,
        cancel: CancellationToken,
        entry: Option<(DiagRange, &str, &str)>,
    ) {
        let originals = entry
            .into_iter()
            .map(|(range, translated, original)| DiagRestoreEntry {
                range,
                translated_message: translated.to_owned(),
                original_message: original.to_owned(),
            })
            .collect();
        self.diag_states.insert(
            uri.to_owned(),
            DiagUriState {
                generation,
                seq: 1,
                cancel,
                originals,
            },
        );
    }

    #[cfg(test)]
    pub(super) async fn lock_diag_commit_for_test(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.diag_commit_lock.lock().await
    }

    /// Register a tracked hover request ID with a fresh sequence number and cancellation token.
    pub(super) fn register_hover(&self, id: RpcId) {
        if self.hover_cancels.len() >= MAX_PENDING_HOVERS && !self.hover_cancels.contains_key(&id) {
            let oldest = self
                .hover_cancels
                .iter()
                .min_by_key(|entry| entry.value().0)
                .map(|entry| entry.key().clone());
            if let Some(key) = oldest
                && let Some((_, (_, evicted))) = self.hover_cancels.remove(&key)
            {
                evicted.cancel();
            }
        }
        let seq = self.hover_seq.fetch_add(1, Ordering::Relaxed);
        let token = self.child_shutdown_token();
        if let Some((_, old)) = self.hover_cancels.insert(id, (seq, token)) {
            old.cancel();
        }
    }

    /// Cancel and remove a tracked hover request ID.
    pub(super) fn cancel_hover(&self, id: &RpcId) {
        if let Some((_, (_, token))) = self.hover_cancels.remove(id) {
            token.cancel();
        }
    }

    /// Remove a tracked hover request ID only if its sequence matches `seq`.
    pub(super) fn remove_hover_if_seq(&self, id: &RpcId, seq: u64) {
        self.hover_cancels.remove_if(id, |_, (s, _)| *s == seq);
    }

    /// Clear and cancel all diagnostic state for a single URI (e.g. on `textDocument/didClose`).
    fn clear_diagnostics_for_uri(&self, uri: &str) {
        if let Some((_, state)) = self.diag_states.remove(uri) {
            state.cancel.cancel();
        }
    }

    /// Serialize `textDocument/didClose` diagnostic cleanup under `diag_commit_lock`.
    pub(super) async fn handle_did_close(&self, uri: &str) {
        let _commit_guard = self.diag_commit_lock.lock().await;
        self.clear_diagnostics_for_uri(uri);
    }

    /// Cancel the proxy shutdown token plus every in-flight hover and diagnostic task token.
    ///
    /// # Panics
    /// Panics if the internal shutdown token lock is poisoned.
    pub(super) fn cancel_all_in_flight(&self) {
        self.shutdown
            .read()
            .expect("shutdown token lock poisoned")
            .cancel();

        self.hover_cancels.retain(|_, (_, token)| {
            token.cancel();
            false
        });
        self.diag_states.retain(|_, state| {
            state.cancel.cancel();
            false
        });
    }

    /// Evict only the single least-recently-used diagnostic URI entry when at capacity.
    fn evict_oldest_diag_uri(&self, incoming_uri: &str) {
        if self.diag_states.len() < MAX_TRACKED_DIAG_URIS
            || self.diag_states.contains_key(incoming_uri)
        {
            return;
        }
        let oldest = self
            .diag_states
            .iter()
            .min_by_key(|entry| entry.value().seq)
            .map(|entry| entry.key().clone());
        if let Some(key) = oldest
            && let Some((_, evicted)) = self.diag_states.remove(&key)
        {
            evicted.cancel.cancel();
        }
    }

    /// Cheap O(1) atomic-refcount snapshot of the active proxy configuration.
    ///
    /// # Panics
    /// Panics if the internal config lock is poisoned.
    pub(super) fn current_config(&self) -> Arc<ZedConfig> {
        Arc::clone(&self.config.read().expect("proxy config lock poisoned"))
    }

    fn apply_loaded_config(
        &self,
        cfg: ZedConfig,
        runtime_cfg: rstrans_protocol::config::RuntimeConfig,
    ) {
        let cache_cfg = runtime_cfg.cache.clone();
        let _ = self.engine.update_config(runtime_cfg);
        if let Some(cache) = &self.cache {
            cache.update_config_now(cache_cfg);
        }
        let diag_disabled = !cfg.proxy.translate_diagnostics;
        *self.config.write().expect("proxy config lock poisoned") = Arc::new(cfg);
        if diag_disabled {
            for entry in &self.diag_states {
                entry.value().cancel.cancel();
            }
        }
    }

    /// Bind the workspace root discovered from LSP `initialize` and reload project-level config.
    ///
    /// # Panics
    /// Panics if the internal config paths lock is poisoned.
    pub(super) fn set_workspace_root(&self, root: &Path) {
        let mut guard = self
            .config_paths
            .write()
            .expect("proxy config_paths lock poisoned");
        let mut next = ConfigPaths::discover(Some(root));
        if guard
            .as_ref()
            .is_none_or(|existing| existing.global_zed_settings.is_none())
        {
            next.global_zed_settings = None;
        }
        let switched_workspace = guard.as_ref().is_some_and(|existing| {
            (existing.project_standalone.is_some() || existing.project_zed_settings.is_some())
                && (existing.project_standalone != next.project_standalone
                    || existing.project_zed_settings != next.project_zed_settings)
        });
        *guard = Some(next);
        drop(guard);
        if !self.reload_config() && switched_workspace {
            let default_cfg = ZedConfig::default();
            if let Ok(default_rt) = default_cfg.to_runtime_config() {
                self.apply_loaded_config(default_cfg, default_rt);
                tracing::warn!(
                    workspace = %root.display(),
                    "proxy workspace switch encountered invalid config; reset to defaults"
                );
            }
        }
    }

    /// Reload configuration from the active `ConfigPaths` in place without restarting the
    /// proxied language server (triggered by LSP `initialize` / `workspace/didChangeConfiguration`).
    ///
    /// # Panics
    /// Panics if an internal config lock is poisoned.
    pub(super) fn reload_config(&self) -> bool {
        let Some(paths) = self
            .config_paths
            .read()
            .expect("proxy config_paths lock poisoned")
            .clone()
        else {
            return false;
        };

        match load_config_from_paths(&paths)
            .and_then(|(cfg, source)| Ok((cfg.to_runtime_config()?, cfg, source)))
        {
            Ok((runtime_cfg, cfg, source)) => {
                self.apply_loaded_config(cfg, runtime_cfg);
                tracing::info!(?source, "proxy configuration reloaded");
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "proxy reload ignored invalid config file");
                false
            }
        }
    }

    /// Translate a `textDocument/hover` response JSON **in place**, preserving all non-standard
    /// fields (such as `rust-analyzer`'s `actions` array and `range`) as well as all fenced code
    /// blocks, signatures, and Markdown links inside the translated document.
    ///
    /// Enforces `proxy.hover_timeout_ms`: on timeout, returns `None` immediately so the caller
    /// forwards the original bytes, while continuing the batch translation in the background to
    /// warm the shared SQLite/L1 cache for the next hover.
    pub(super) async fn translate_hover_response(
        self: &Arc<Self>,
        cancel: CancellationToken,
        mut response: Value,
    ) -> Option<Value> {
        let cfg = self.current_config();
        if !cfg.proxy.translate_hover {
            return None;
        }
        let result = response.get_mut("result")?;
        if result.is_null() {
            return None;
        }

        let original_md = extract_hover_markdown(result)?;
        let heading_mode = ClangdHeadingMode::from(cfg.proxy.strip_clangd_heading);
        let segments = split_hover_markdown(&original_md, heading_mode);
        let items: Vec<String> = segments
            .iter()
            .flat_map(|seg| match seg {
                HoverSegment::Prose { sentences, .. } => sentences.as_slice(),
                HoverSegment::Verbatim(_) => &[],
            })
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect();
        if items.is_empty() {
            return None;
        }

        let timeout = Duration::from_millis(cfg.proxy.hover_timeout_ms.max(100));

        // Detached batch task: on timeout, continues in the background so every paragraph warms
        // the shared SQLite/L1 cache for subsequent hovers.
        let engine = self.engine.clone();
        let req = standard_batch_request(items, &cfg);
        let batch_cancel = cancel.clone();
        let task = tokio::spawn(async move { engine.translate_batch(req, batch_cancel).await });

        let batch = match tokio::time::timeout(timeout, task).await {
            Ok(Ok(Ok(batch))) => batch,
            Ok(Ok(Err(err))) => {
                tracing::debug!(error = %err, "proxy hover translation failed");
                return None;
            }
            Ok(Err(_join_err)) => return None,
            Err(_elapsed) => {
                tracing::debug!(
                    timeout_ms = cfg.proxy.hover_timeout_ms,
                    "proxy hover translation timed out; returning original hover while warming cache"
                );
                return None;
            }
        };

        if cancel.is_cancelled() {
            return None;
        }

        let translated_md = reassemble_hover_markdown(&original_md, &segments, &batch.items)?;
        let patched = format_hover_markdown(
            &original_md,
            Cow::Owned(translated_md),
            cfg.proxy.hover_content_mode,
        );
        drop(original_md);
        if set_hover_markdown(result, patched) {
            Some(response)
        } else {
            None
        }
    }

    /// Spawn phase-2 asynchronous translation for a `textDocument/publishDiagnostics` notification
    /// after phase-1 has already forwarded the original bytes with zero latency.
    #[cfg(test)]
    fn spawn_diagnostics_translation(
        self: &Arc<Self>,
        notification: Value,
        to_client: mpsc::Sender<Vec<u8>>,
    ) {
        if let Some(prepared) = self.prepare_diagnostics_translation(notification) {
            self.spawn_prepared_diagnostics_translation(prepared, to_client);
        }
    }

    /// Serialize phase-1 diagnostic passthrough with generation/cancel preparation and phase-2
    /// commits so an older generation can never enqueue stale diagnostics after a newer publish
    /// (including empty clears) or after `didClose`.
    pub(super) async fn handle_publish_diagnostics(
        self: &Arc<Self>,
        raw: Vec<u8>,
        notification: Value,
        to_client: &mpsc::Sender<Vec<u8>>,
    ) {
        let prepared = {
            let _commit_guard = self.diag_commit_lock.lock().await;
            let prepared = self.prepare_diagnostics_translation(notification);
            let _ = to_client.send(raw).await;
            prepared
        };
        if let Some(prepared) = prepared {
            self.spawn_prepared_diagnostics_translation(prepared, to_client.clone());
        }
    }

    fn prepare_diagnostics_translation(&self, notification: Value) -> Option<PreparedDiagnostics> {
        let params = notification.get("params")?;
        let uri_str = params.get("uri").and_then(Value::as_str)?;
        let diags = params.get("diagnostics").and_then(Value::as_array)?;

        let cfg = self.current_config();
        if !cfg.proxy.translate_diagnostics {
            // Only bump/clear already-tracked URIs so stale restore entries are invalidated
            // without allocating dead entries for untracked URIs while disabled.
            if let Some(mut existing) = self.diag_states.get_mut(uri_str) {
                let seq = self.diag_seq.fetch_add(1, Ordering::Relaxed);
                let (_, old_cancel) = existing.advance(seq, self.child_shutdown_token());
                drop(existing);
                old_cancel.cancel();
            }
            return None;
        }

        // Bump generation, cancel any previous in-flight URI task, and clear this URI's
        // restore entries atomically under the shard lock — even when `diags` is empty.
        self.evict_oldest_diag_uri(uri_str);
        let seq = self.diag_seq.fetch_add(1, Ordering::Relaxed);
        let uri_cancel = self.child_shutdown_token();
        let (generation, old_cancel) = match self.diag_states.entry(uri_str.to_owned()) {
            dashmap::Entry::Occupied(mut occ) => {
                let (generation, old) = occ.get_mut().advance(seq, uri_cancel.clone());
                (generation, Some(old))
            }
            dashmap::Entry::Vacant(vac) => {
                vac.insert(DiagUriState {
                    generation: 1,
                    seq,
                    cancel: uri_cancel.clone(),
                    originals: Vec::new(),
                });
                (1, None)
            }
        };
        if let Some(old) = old_cancel {
            old.cancel();
        }

        if diags.is_empty() {
            return None;
        }
        let uri = uri_str.to_owned();

        // Preserve exact diagnostic indices so malformed entries without string `message`
        // never misalign subsequent translations.
        let mut indices = Vec::with_capacity(diags.len());
        let mut messages = Vec::with_capacity(diags.len());
        for (idx, diag) in diags.iter().enumerate() {
            if let Some(msg) = diag.get("message").and_then(Value::as_str) {
                indices.push(idx);
                messages.push(msg.to_owned());
            }
        }
        if messages.is_empty() {
            return None;
        }

        Some(PreparedDiagnostics {
            uri,
            generation,
            uri_cancel,
            notification,
            indices,
            messages,
        })
    }

    fn spawn_prepared_diagnostics_translation(
        self: &Arc<Self>,
        mut prepared: PreparedDiagnostics,
        to_client: mpsc::Sender<Vec<u8>>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let cfg = this.current_config();
            let req = standard_batch_request(prepared.messages, &cfg);
            let Ok(batch) = this
                .engine
                .translate_batch(req, prepared.uri_cancel.clone())
                .await
            else {
                return;
            };

            // Serialize commit + send so an older generation can never overtake a newer clear
            // or publish. `diag_commit_lock` is NEVER held across `translate_batch`.
            let _commit_guard = this.diag_commit_lock.lock().await;
            if prepared.uri_cancel.is_cancelled()
                || !this.current_config().proxy.translate_diagnostics
            {
                return;
            }
            if this.apply_translated_diagnostics(
                &prepared.uri,
                prepared.generation,
                &prepared.uri_cancel,
                &mut prepared.notification,
                &prepared.indices,
                batch.items,
            ) && !prepared.uri_cancel.is_cancelled()
                && let Ok(payload) = serde_json::to_vec(&prepared.notification)
            {
                let _ = to_client.send(payload).await;
            }
        });
    }

    fn apply_translated_diagnostics(
        &self,
        uri: &str,
        generation: u64,
        cancel: &CancellationToken,
        notification: &mut Value,
        indices: &[usize],
        items: Vec<rstrans_engine::pipeline::BatchTranslateItem>,
    ) -> bool {
        let Some(diags_mut) = notification
            .get_mut("params")
            .and_then(|p| p.get_mut("diagnostics"))
            .and_then(Value::as_array_mut)
        else {
            return false;
        };

        let mut changed = false;
        let mut entries = Vec::with_capacity(indices.len());
        for (&idx, item) in indices.iter().zip(items) {
            let Some(diag) = diags_mut.get_mut(idx) else {
                continue;
            };
            let Some(orig_msg_str) = diag.get("message").and_then(Value::as_str) else {
                continue;
            };
            let trimmed_trans = item.text.trim();
            if item.skipped || trimmed_trans.is_empty() || trimmed_trans == orig_msg_str.trim() {
                continue;
            }
            let cleaned_text = normalize_cjk_translation_punctuation(trimmed_trans);
            let cleaned_trimmed = cleaned_text.trim();
            if cleaned_trimmed.is_empty() || cleaned_trimmed == orig_msg_str.trim() {
                continue;
            }
            let orig_msg = orig_msg_str.to_owned();
            let combined = format!("{orig_msg}\n{cleaned_trimmed}");
            if let Some(range) = diag_range_tuple(diag) {
                entries.push(DiagRestoreEntry {
                    range,
                    translated_message: combined.clone(),
                    original_message: orig_msg,
                });
            }
            if let Some(obj) = diag.as_object_mut() {
                obj.insert("message".to_owned(), Value::String(combined));
                changed = true;
            }
        }

        // Atomically verify generation & cancellation while holding the URI shard write lock so
        // `didClose` or a newer `publishDiagnostics` cannot race with committing `originals`.
        let Some(mut state) = self.diag_states.get_mut(uri) else {
            return false;
        };
        if state.generation != generation || state.cancel.is_cancelled() || cancel.is_cancelled() {
            return false;
        }
        state.seq = self.diag_seq.fetch_add(1, Ordering::Relaxed);
        state.originals = entries;
        changed
    }

    /// Restore original English diagnostic messages in an uplink `textDocument/codeAction` request
    /// so backend Quick Fixes (`clangd`, `gopls`, `rust-analyzer`) never fail due to translated text.
    pub(super) fn restore_code_action_diagnostics(&self, req: &mut Value) -> bool {
        let Some(params) = req.get_mut("params").and_then(Value::as_object_mut) else {
            return false;
        };
        let Some(uri) = params
            .get("textDocument")
            .and_then(|td| td.get("uri"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        let Some(mut state_guard) = self.diag_states.get_mut(uri) else {
            return false;
        };
        // Keep active open URIs hot in the LRU eviction order.
        state_guard.seq = self.diag_seq.fetch_add(1, Ordering::Relaxed);
        if state_guard.originals.is_empty() {
            return false;
        }
        let Some(diags) = params
            .get_mut("context")
            .and_then(|c| c.get_mut("diagnostics"))
            .and_then(Value::as_array_mut)
        else {
            return false;
        };

        let entries = &state_guard.originals;
        let mut modified = false;
        for diag in diags {
            let Some(msg) = diag.get("message").and_then(Value::as_str) else {
                continue;
            };
            let range = diag_range_tuple(diag);
            let matched = range
                .and_then(|r| {
                    entries
                        .iter()
                        .find(|e| e.range == r && e.translated_message == msg)
                })
                .or_else(|| entries.iter().find(|e| e.translated_message == msg));
            if let Some(entry) = matched
                && let Some(obj) = diag.as_object_mut()
            {
                obj.insert(
                    "message".to_owned(),
                    Value::String(entry.original_message.clone()),
                );
                modified = true;
            }
        }
        modified
    }
}

fn diag_range_tuple(diag: &Value) -> Option<DiagRange> {
    let range = diag.get("range")?;
    let start = range.get("start")?;
    let end = range.get("end")?;
    Some((
        u32::try_from(start.get("line")?.as_u64()?).ok()?,
        u32::try_from(start.get("character")?.as_u64()?).ok()?,
        u32::try_from(end.get("line")?.as_u64()?).ok()?,
        u32::try_from(end.get("character")?.as_u64()?).ok()?,
    ))
}

/// Split LSP hover Markdown into ordered [`HoverSegment`] blocks so code blocks, horizontal rules,
/// clangd signature headings, and reference link definitions stay verbatim while soft-wrapped
/// Rustdoc/Doxygen paragraphs are unwrapped into full sentences and link URLs are shielded.
fn split_hover_markdown(markdown: &str, heading_mode: ClangdHeadingMode) -> Vec<HoverSegment> {
    let mut lines = split_lines_all_eols(markdown).peekable();
    let mut splitter = HoverSplitter::new(collect_ref_link_defs(markdown), heading_mode);
    while let Some(line) = lines.next() {
        let next = lines.peek().copied();
        splitter.push_line(line, next);
    }
    splitter.finish()
}

struct HoverSplitter<'a> {
    ref_defs: HashMap<String, String>,
    heading_mode: ClangdHeadingMode,
    segments: Vec<HoverSegment>,
    active_fence: Option<(char, usize, FenceContext, Vec<&'a str>)>,
    verbatim_lines: Vec<&'a str>,
    in_table: bool,
    prose_prefix: &'a str,
    prose_lines: Vec<&'a str>,
    prev_blank: bool,
}

impl<'a> HoverSplitter<'a> {
    fn new(ref_defs: HashMap<String, String>, heading_mode: ClangdHeadingMode) -> Self {
        Self {
            ref_defs,
            heading_mode,
            segments: Vec::new(),
            active_fence: None,
            verbatim_lines: Vec::new(),
            in_table: false,
            prose_prefix: "",
            prose_lines: Vec::new(),
            prev_blank: true,
        }
    }

    fn flush_verbatim(&mut self) {
        self.in_table = false;
        if !self.verbatim_lines.is_empty() {
            self.segments
                .push(HoverSegment::Verbatim(self.verbatim_lines.join("\n")));
            self.verbatim_lines.clear();
        }
    }

    fn flush_prose(&mut self) {
        let taken_prefix = std::mem::take(&mut self.prose_prefix);
        if !self.prose_lines.is_empty() {
            let joined = self.prose_lines.join(" ");
            let (masked_text, link_targets) =
                mask_markdown_links_with_refs(&joined, &self.ref_defs);
            let link_presence = if link_targets.is_empty() {
                LinkPresence::None
            } else {
                LinkPresence::Present
            };
            let sentences =
                split_sentences_for_translation(masked_text.into_owned(), link_presence);
            self.segments.push(HoverSegment::Prose {
                prefix: taken_prefix.to_owned(),
                sentences,
                link_targets,
            });
            self.prose_lines.clear();
        }
    }

    fn consume_active_fence(&mut self, line: &'a str) -> bool {
        let Some((fence_char, fence_len, ctx)) = self
            .active_fence
            .as_ref()
            .map(|(fc, fl, ctx, _)| (*fc, *fl, *ctx))
        else {
            return false;
        };
        let close_candidate = match ctx {
            FenceContext::TopLevel => line,
            FenceContext::Blockquote(depth) => {
                let Some(inner) = strip_n_blockquote_markers(line, depth) else {
                    if let Some((_, _, _, buf)) = self.active_fence.take() {
                        self.segments.push(HoverSegment::Verbatim(buf.join("\n")));
                        self.prev_blank = true;
                    }
                    return false;
                };
                inner
            }
        };
        if let Some((_, _, _, buf)) = self.active_fence.as_mut() {
            buf.push(line);
            if is_closing_fence(close_candidate, fence_char, fence_len) {
                let block = buf.join("\n");
                self.active_fence = None;
                self.segments.push(HoverSegment::Verbatim(block));
                self.prev_blank = true;
            }
        }
        true
    }

    fn push_line(&mut self, line: &'a str, next_line: Option<&'a str>) {
        if self.consume_active_fence(line) {
            return;
        }
        let trimmed = line.trim();

        // Check 4-space indented code BEFORE opening_fence so indented ``` stays verbatim,
        // and keep lines like `* ptr = 2;` inside an already-open indented code block.
        let in_indented_code = !self.verbatim_lines.is_empty() && !self.in_table;
        if is_indented_code_line(line)
            && (in_indented_code || !is_list_item(trimmed))
            && self.prose_lines.is_empty()
            && (self.prev_blank || in_indented_code)
        {
            self.in_table = false;
            self.verbatim_lines.push(line);
            self.prev_blank = false;
            return;
        }

        if let Some((fence_char, fence_len)) = opening_fence(line) {
            self.flush_verbatim();
            self.flush_prose();
            self.active_fence = Some((fence_char, fence_len, FenceContext::TopLevel, vec![line]));
            self.prev_blank = false;
            return;
        }

        if trimmed.is_empty() {
            self.flush_verbatim();
            self.flush_prose();
            self.prev_blank = true;
            return;
        }

        let starts_block_interrupt = trimmed.starts_with('>')
            || is_list_item(trimmed)
            || split_heading_prefix(trimmed).is_some()
            || is_horizontal_rule(trimmed);
        let starts_pipeless_table = !starts_block_interrupt
            && line.contains('|')
            && next_line.is_some_and(|n| is_gfm_table_separator(n.trim()));
        if is_table_row(trimmed)
            || starts_pipeless_table
            || (self.in_table
                && !starts_block_interrupt
                && (line.contains('|') || is_gfm_table_separator(trimmed)))
        {
            if !self.in_table {
                self.flush_verbatim();
            }
            self.flush_prose();
            self.in_table = true;
            self.verbatim_lines.push(line);
            self.prev_blank = false;
            return;
        }
        self.flush_verbatim();

        if !self.prose_lines.is_empty() && is_setext_h1_underline(trimmed) {
            self.flush_prose();
            self.segments.push(HoverSegment::Verbatim(line.to_owned()));
            self.prev_blank = false;
            return;
        }

        if is_horizontal_rule(trimmed)
            || is_ref_link_def(trimmed)
            || (self.heading_mode == ClangdHeadingMode::KeepVerbatim
                && is_clangd_signature_heading(trimmed))
        {
            self.flush_prose();
            self.segments.push(HoverSegment::Verbatim(line.to_owned()));
            self.prev_blank = false;
            return;
        }

        if let Some((_, heading_body)) = split_heading_prefix(trimmed) {
            let prefix_len = trimmed.len() - heading_body.len();
            self.push_heading(line, &trimmed[..prefix_len], heading_body);
            return;
        }

        if let Some((q_prefix, q_body, q_depth)) = strip_blockquote_prefix_with_depth(line) {
            self.push_blockquote_line(line, q_prefix, q_body, q_depth);
            return;
        }

        if self.try_push_prefixed_prose(line) {
            return;
        }

        self.push_plain_prose_line(line, trimmed);
    }

    fn push_heading(&mut self, line: &'a str, heading_prefix: &'a str, heading_body: &'a str) {
        self.flush_prose();
        if heading_body.is_empty() {
            self.segments.push(HoverSegment::Verbatim(line.to_owned()));
        } else {
            let (masked_text, link_targets) =
                mask_markdown_links_with_refs(heading_body, &self.ref_defs);
            self.segments.push(HoverSegment::Prose {
                prefix: heading_prefix.to_owned(),
                sentences: vec![masked_text.into_owned()],
                link_targets,
            });
        }
        self.prev_blank = false;
    }

    fn push_plain_prose_line(&mut self, line: &'a str, trimmed: &'a str) {
        let (clean_trimmed, has_hard_break) = strip_hard_break(line, trimmed);
        if !clean_trimmed.is_empty() {
            self.prose_lines.push(clean_trimmed);
        }
        if has_hard_break {
            self.flush_prose();
        }
        self.prev_blank = false;
    }

    fn try_push_prefixed_prose(&mut self, line: &'a str) -> bool {
        if let Some((list_prefix, body)) = split_list_prefix(line) {
            self.flush_prose();
            let (clean_body, has_hard_break) = strip_hard_break(line, body);
            self.prose_prefix = list_prefix;
            if !clean_body.is_empty() {
                self.prose_lines.push(clean_body);
            }
            if has_hard_break {
                self.flush_prose();
            }
            self.prev_blank = false;
            return true;
        }
        if let Some((tag_prefix, body)) = split_doxygen_tag_prefix(line) {
            self.flush_prose();
            let (clean_body, has_hard_break) = strip_hard_break(line, body);
            if clean_body.is_empty() {
                self.segments.push(HoverSegment::Verbatim(line.to_owned()));
            } else {
                self.prose_prefix = tag_prefix;
                self.prose_lines.push(clean_body);
                if has_hard_break {
                    self.flush_prose();
                }
            }
            self.prev_blank = false;
            return true;
        }
        false
    }

    fn push_blockquote_line(
        &mut self,
        line: &'a str,
        q_prefix: &'a str,
        q_body: &'a str,
        q_depth: usize,
    ) {
        let q_trimmed = q_body.trim();
        if q_trimmed.is_empty() {
            self.flush_prose();
            self.prev_blank = true;
            return;
        }
        if let Some((fc, fl)) = opening_fence(q_body) {
            self.flush_prose();
            self.active_fence = Some((fc, fl, FenceContext::Blockquote(q_depth), vec![line]));
            self.prev_blank = false;
            return;
        }
        if is_horizontal_rule(q_trimmed) {
            self.flush_prose();
            self.segments.push(HoverSegment::Verbatim(line.to_owned()));
            self.prev_blank = false;
            return;
        }
        if let Some((_, heading_body)) = split_heading_prefix(q_trimmed) {
            let body_leading_ws = q_body.len() - q_body.trim_start().len();
            let heading_prefix_len = q_trimmed.len() - heading_body.len();
            let combined_len = q_prefix.len() + body_leading_ws + heading_prefix_len;
            self.push_heading(line, &line[..combined_len], heading_body);
            return;
        }
        if let Some((item_prefix, item_body)) = split_list_prefix(q_body) {
            self.flush_prose();
            let (clean_body, has_hard_break) = strip_hard_break(line, item_body);
            let combined_len = q_prefix.len() + item_prefix.len();
            self.prose_prefix = &line[..combined_len];
            if !clean_body.is_empty() {
                self.prose_lines.push(clean_body);
            }
            if has_hard_break {
                self.flush_prose();
            }
            self.prev_blank = false;
            return;
        }
        let continues_quote = self.prose_prefix == q_prefix && !self.prose_lines.is_empty();
        if !continues_quote {
            self.flush_prose();
            self.prose_prefix = q_prefix;
        }
        let (clean_trimmed, has_hard_break) = strip_hard_break(line, q_trimmed);
        if !clean_trimmed.is_empty() {
            self.prose_lines.push(clean_trimmed);
        }
        if has_hard_break {
            self.flush_prose();
        }
        self.prev_blank = false;
    }

    fn finish(mut self) -> Vec<HoverSegment> {
        if let Some((_, _, _, buf)) = self.active_fence.take() {
            self.segments.push(HoverSegment::Verbatim(buf.join("\n")));
        }
        self.flush_verbatim();
        self.flush_prose();
        self.segments
    }
}

fn strip_hard_break<'a>(line: &'a str, body: &'a str) -> (&'a str, bool) {
    let trailing_bs = has_backslash_hard_break(body);
    let clean = if trailing_bs {
        body.strip_suffix('\\').unwrap_or(body).trim_end()
    } else {
        body
    };
    (clean, line.ends_with("  ") || trailing_bs)
}

fn eq_ignore_cr(a: &str, b: &str) -> bool {
    split_lines_all_eols(a).eq(split_lines_all_eols(b))
}

/// Reassemble translated prose blocks and verbatim code/signature/link blocks in exact order.
/// Returns `None` if no prose segment changed or the final reassembled text equals `original_md`.
fn reassemble_hover_markdown(
    original_md: &str,
    segments: &[HoverSegment],
    translated_items: &[rstrans_engine::pipeline::BatchTranslateItem],
) -> Option<String> {
    let mut item_iter = translated_items.iter();
    let mut any_changed = false;
    let mut prev_was_prose = false;
    let est_len: usize = segments
        .iter()
        .map(|s| match s {
            HoverSegment::Verbatim(raw) => raw.len() + 2,
            HoverSegment::Prose {
                prefix, sentences, ..
            } => prefix.len() + sentences.iter().map(String::len).sum::<usize>() + 16,
        })
        .sum();
    let mut out = String::with_capacity(est_len);

    for seg in segments {
        match seg {
            HoverSegment::Verbatim(raw) => {
                if !out.is_empty() {
                    if prev_was_prose && is_setext_h1_underline(raw.trim()) {
                        out.push('\n');
                    } else {
                        out.push_str("\n\n");
                    }
                }
                out.push_str(raw);
                prev_was_prose = false;
            }
            HoverSegment::Prose {
                prefix,
                sentences,
                link_targets,
            } => {
                let mut para = String::new();
                for sentence in sentences {
                    if sentence.trim().is_empty() {
                        continue;
                    }
                    let (chosen, is_translated) = match item_iter.next() {
                        Some(item)
                            if !item.skipped
                                && !item.text.trim().is_empty()
                                && item.text.trim() != sentence.trim() =>
                        {
                            (item.text.as_str(), true)
                        }
                        _ => (sentence.as_str(), false),
                    };
                    let links_restored = restore_markdown_links(chosen, link_targets);
                    let restored = if is_translated {
                        let balanced = sanitize_unbalanced_backticks(&links_restored);
                        match fix_cjk_markdown_emphasis(&balanced) {
                            Cow::Borrowed(_) => match balanced {
                                Cow::Borrowed(_) => links_restored,
                                Cow::Owned(s) => Cow::Owned(s),
                            },
                            Cow::Owned(s) => Cow::Owned(s),
                        }
                    } else {
                        links_restored
                    };
                    let piece = restored.trim();
                    if piece.is_empty() {
                        continue;
                    }
                    if is_translated
                        && !any_changed
                        && piece != restore_markdown_links(sentence, link_targets).trim()
                    {
                        any_changed = true;
                    }
                    if !para.is_empty() && needs_sentence_join_space(&para, piece) {
                        para.push(' ');
                    }
                    para.push_str(piece);
                }
                if para.is_empty() {
                    continue;
                }
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(prefix);
                out.push_str(&para);
                prev_was_prose = true;
            }
        }
    }

    (any_changed && !eq_ignore_cr(out.trim(), original_md.trim())).then_some(out)
}

const fn is_cjk_join_punct(c: char) -> bool {
    matches!(
        c,
        '。' | '？'
            | '！'
            | '；'
            | '：'
            | '，'
            | '、'
            | '）'
            | '】'
            | '》'
            | '”'
            | '’'
            | '」'
            | '』'
            | '〕'
            | '］'
            | '｝'
    )
}

fn needs_sentence_join_space(prev: &str, next: &str) -> bool {
    let Some(last) = prev.chars().next_back() else {
        return false;
    };
    if is_cjk_join_punct(last) {
        return false;
    }
    if next.chars().next().is_some_and(is_cjk_join_punct) {
        return false;
    }
    true
}

/// Split span-heavy or multi-sentence prose paragraphs into individual sentences so HTML-based
/// MT engines (`google2`) never reorder, drop, or duplicate `<span class="notranslate">` tags
/// across sentence boundaries. Short simple paragraphs stay intact for better MT context.
fn split_sentences_for_translation(
    masked_text: String,
    link_presence: LinkPresence,
) -> Vec<String> {
    let parts = split_sentences(&masked_text);
    if parts.len() <= 1 {
        return vec![masked_text];
    }
    if link_presence == LinkPresence::Present
        || masked_text.len() > 200
        || count_inline_code_spans(&masked_text) >= 3
    {
        parts.into_iter().map(str::to_owned).collect()
    } else {
        vec![masked_text]
    }
}

fn count_inline_code_spans(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0_usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(end) = skip_inline_code_span(bytes, i) {
                count += 1;
                i = end;
            } else {
                let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                i += ticks;
            }
            continue;
        }
        i += 1;
    }
    count
}

fn ends_with_abbreviation(prefix: &str) -> bool {
    const ABBREVS: [&str; 29] = [
        "e.g.", "i.e.", "etc.", "vs.", "cf.", "al.", "fig.", "no.", "dr.", "mr.", "mrs.", "ms.",
        "prof.", "inc.", "ltd.", "st.", "v.", "resp.", "approx.", "min.", "max.", "ref.", "sec.",
        "ch.", "vol.", "p.", "pp.", "n.b.", "viz.",
    ];
    for abbr in ABBREVS {
        if prefix.len() < abbr.len() {
            continue;
        }
        let split = prefix.len() - abbr.len();
        if !prefix.is_char_boundary(split) {
            continue;
        }
        if prefix[split..].eq_ignore_ascii_case(abbr)
            && (split == 0
                || prefix[..split]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_'))
        {
            return true;
        }
    }
    false
}

/// Split `text` into sentences outside inline code spans, Markdown brackets `[...]`, and
/// parentheses `(...)`.
fn split_sentences(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0_usize;
    let mut bracket_depth = 0_usize;
    let mut paren_depth = 0_usize;
    let mut i = 0_usize;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = skip_backtick_run_or_span(bytes, i);
            continue;
        }
        match bytes[i] {
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'.' | b'?' | b'!' if bracket_depth == 0 && paren_depth == 0 => {
                let punct = bytes[i];
                // Skip ellipsis (`...`) and known abbreviations (`e.g.`, `i.e.`, `etc.`).
                let is_ellipsis = punct == b'.'
                    && ((i > 0 && bytes[i - 1] == b'.')
                        || (i + 1 < bytes.len() && bytes[i + 1] == b'.'));
                let skip_abbr = punct == b'.' && ends_with_abbreviation(&text[start..=i]);
                if !is_ellipsis && !skip_abbr {
                    // Allow optional closing quotes immediately after `.` / `?` / `!`.
                    let mut end = i + 1;
                    while end < bytes.len() {
                        let rest = &text[end..];
                        if let Some(ch) = rest.chars().next()
                            && matches!(ch, '"' | '\'' | '”' | '’' | ')')
                        {
                            end += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    if end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
                        let mut next = end;
                        while next < bytes.len() && matches!(bytes[next], b' ' | b'\t') {
                            next += 1;
                        }
                        if let Some(next_ch) = text[next..].chars().next() {
                            // Do not split on Rust macro invocation `!` (e.g. `panic! `SYM0``).
                            let is_macro_bang = punct == b'!'
                                && end == i + 1
                                && i > 0
                                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
                                && matches!(next_ch, '`' | '[' | '(' | '{');
                            let starts_sentence = next_ch.is_ascii_uppercase()
                                || next_ch.is_ascii_digit()
                                || matches!(
                                    next_ch,
                                    '`' | '[' | '(' | '*' | '_' | '"' | '“' | '\''
                                )
                                || (!next_ch.is_ascii() && next_ch.is_alphabetic());
                            if !is_macro_bang && starts_sentence {
                                let slice = text[start..end].trim();
                                if !slice.is_empty() {
                                    out.push(slice);
                                }
                                start = next;
                                i = next;
                                continue;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }

    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Check whether `label` is strictly a single inline code span (e.g. `` `Send` ``,
/// `` ``Arc<T>`` ``, or `<code>Arc</code>`) with no surrounding prose text.
fn is_pure_code_span(label: &str) -> bool {
    let trimmed = label.trim();
    if trimmed.starts_with('`') {
        return skip_inline_code_span(trimmed.as_bytes(), 0)
            .is_some_and(|end| end == trimmed.len());
    }
    trimmed.starts_with('<')
        && match_html_code_span(trimmed, 0).is_some_and(|end| end == trimmed.len())
}

/// Returns `true` for link labels that are pure code identifiers even without backticks
/// (e.g. `RefCell<T>`, `std::fmt::Error`, `make_mut`, `println!`, `foo()`), while keeping English
/// prose labels (`Formatter struct`, `_here_`, `WARNING`, `trait`) translatable.
fn is_untranslatable_code_label(label: &str) -> bool {
    if is_pure_code_span(label) {
        return true;
    }
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }
    // Emphasis wrappers like `_here_` or `*note*` are prose, not snake_case identifiers.
    let is_emphasis_wrapper =
        (trimmed.starts_with('_') && trimmed.ends_with('_') && trimmed.len() >= 2)
            || (trimmed.starts_with('*') && trimmed.ends_with('*') && trimmed.len() >= 2);
    if is_emphasis_wrapper {
        return false;
    }
    // Pure ALL-CAPS prose words like `WARNING` or `NOTE` remain translatable.
    if trimmed.len() > 1 && trimmed.chars().all(|c| c.is_ascii_uppercase()) {
        return false;
    }
    trimmed.contains("::")
        || (trimmed.contains('<') && trimmed.contains('>'))
        || trimmed.contains('_')
        || trimmed.ends_with('!')
        || trimmed.ends_with("()")
        || trimmed.chars().skip(1).any(char::is_uppercase)
}

struct LinkMasker<'a, 'b> {
    text: &'a str,
    bytes: &'a [u8],
    ref_defs: &'b HashMap<String, String>,
    out: String,
    targets: Vec<MaskedLink>,
    emitted_syms: Vec<(usize, usize, usize)>,
    emitted_code_spans: Vec<(usize, usize)>,
    open_brackets: Vec<usize>,
}

impl<'a, 'b> LinkMasker<'a, 'b> {
    fn new(text: &'a str, ref_defs: &'b HashMap<String, String>) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            ref_defs,
            out: String::with_capacity(text.len()),
            targets: Vec::new(),
            emitted_syms: Vec::new(),
            emitted_code_spans: Vec::new(),
            open_brackets: Vec::new(),
        }
    }

    fn push_or_coalesce_sym(&mut self, mut full: String) {
        if let Some(&(_, sym_end, prev_idx)) = self.emitted_syms.last()
            && self.out.len() == sym_end
            && let Some(MaskedLink::Full(prev_full)) = self.targets.get_mut(prev_idx)
        {
            prev_full.push_str(&full);
            return;
        }
        if let Some(&(code_start, code_end)) = self.emitted_code_spans.last()
            && code_end == self.out.len()
        {
            self.emitted_code_spans.pop();
            let mut combined = String::with_capacity(self.out.len() - code_start + full.len());
            combined.push_str(&self.out[code_start..]);
            combined.push_str(&full);
            self.out.truncate(code_start);
            self.emitted_syms.retain(|&(s, _, _)| s < code_start);
            self.emitted_code_spans.retain(|&(s, _)| s < code_start);
            self.open_brackets.retain(|&p| p < code_start);
            full = combined;
        }
        let idx = self.targets.len();
        self.targets.push(MaskedLink::Full(full));
        let sym_start = self.out.len();
        let _ = write!(self.out, "`SYM{idx}`");
        self.emitted_syms.push((sym_start, self.out.len(), idx));
    }

    fn expand_nested_syms(&self, label_start: usize) -> Cow<'_, str> {
        if !self
            .emitted_syms
            .iter()
            .any(|&(s, e, _)| s >= label_start && e <= self.out.len())
        {
            return Cow::Borrowed(&self.out[label_start..]);
        }
        let mut expanded = String::with_capacity(self.out.len() - label_start + 16);
        let mut cursor = label_start;
        for &(s, e, idx) in self
            .emitted_syms
            .iter()
            .filter(|&&(s, e, _)| s >= label_start && e <= self.out.len())
        {
            expanded.push_str(&self.out[cursor..s]);
            if let Some(MaskedLink::Full(full)) = self.targets.get(idx) {
                expanded.push_str(full);
            } else {
                expanded.push_str(&self.out[s..e]);
            }
            cursor = e;
        }
        expanded.push_str(&self.out[cursor..]);
        Cow::Owned(expanded)
    }

    fn truncate_and_reclaim_nested_syms(&mut self, open_bracket: usize) {
        let tail_from = self
            .emitted_syms
            .iter()
            .filter(|&&(s, _, _)| s >= open_bracket)
            .map(|&(_, _, idx)| idx)
            .min();
        self.emitted_syms.retain(|&(s, _, _)| s < open_bracket);
        self.emitted_code_spans.retain(|&(s, _)| s < open_bracket);
        self.open_brackets.retain(|&p| p < open_bracket);
        if let Some(min_idx) = tail_from
            && self.emitted_syms.iter().all(|&(_, _, idx)| idx < min_idx)
            && self.targets[min_idx..]
                .iter()
                .all(|t| matches!(t, MaskedLink::Full(_)))
        {
            self.targets.truncate(min_idx);
        }
        self.out.truncate(open_bracket);
    }

    fn emit_target_link(&mut self, label: String, target: String) {
        let idx = self.targets.len();
        self.targets.push(MaskedLink::Target { label, target });
        let _ = write!(self.out, "](`LNK{idx}`)");
        let _ = self.open_brackets.pop();
    }

    fn try_mask_inline_link(&mut self, bracket_pos: usize) -> Option<usize> {
        let dest_end = skip_markdown_link_dest(self.bytes, bracket_pos)?;
        if dest_end <= bracket_pos + 3 {
            return None;
        }
        let target = &self.text[bracket_pos + 2..dest_end - 1];
        let open_bracket = *self.open_brackets.last()?;
        let label_start = open_bracket + 1;
        let raw_has_lnk = self.out[label_start..].contains("`LNK");
        let expanded = self.expand_nested_syms(label_start);
        if !raw_has_lnk && (expanded.trim().is_empty() || is_untranslatable_code_label(&expanded)) {
            let full = format!("[{expanded}]({target})");
            drop(expanded);
            self.truncate_and_reclaim_nested_syms(open_bracket);
            self.push_or_coalesce_sym(full);
            return Some(dest_end);
        }
        let label = expanded.into_owned();
        self.emit_target_link(label, target.to_owned());
        Some(dest_end)
    }

    fn try_mask_ref_link(&mut self, bracket_pos: usize) -> Option<usize> {
        let open_bracket = *self.open_brackets.last()?;
        let label_start = open_bracket + 1;
        let raw_has_lnk = self.out[label_start..].contains("`LNK");
        let expanded = self.expand_nested_syms(label_start);
        let (lookup_key, ref_suffix, end_pos) = if self.bytes.get(bracket_pos + 1) == Some(&b'[')
            && let Some(close_pos) = find_ref_close_bracket(self.bytes, bracket_pos + 2)
        {
            let ref_label = &self.text[bracket_pos + 2..close_pos];
            let key = if ref_label.is_empty() {
                normalize_ref_label(&expanded)
            } else {
                normalize_ref_label(ref_label)
            };
            let suffix = &self.text[bracket_pos + 1..=close_pos];
            (key, Some(suffix), close_pos + 1)
        } else {
            (normalize_ref_label(&expanded), None, bracket_pos + 1)
        };

        if lookup_key.is_empty() {
            return None;
        }
        let dest = self.ref_defs.get(&lookup_key)?;
        if !raw_has_lnk && (expanded.trim().is_empty() || is_untranslatable_code_label(&expanded)) {
            let full = if is_resolvable_link_dest(dest) {
                format!("[{expanded}]({dest})")
            } else if let Some(suffix) = ref_suffix {
                format!("[{expanded}]{suffix}")
            } else {
                format!("[{expanded}]")
            };
            drop(expanded);
            self.truncate_and_reclaim_nested_syms(open_bracket);
            self.push_or_coalesce_sym(full);
            return Some(end_pos);
        }

        if is_resolvable_link_dest(dest) {
            let target = dest.clone();
            let label = expanded.into_owned();
            self.emit_target_link(label, target);
            return Some(end_pos);
        }
        None
    }

    fn run(mut self) -> (Cow<'a, str>, Vec<MaskedLink>) {
        let mut i = 0;
        while i < self.bytes.len() {
            if self.bytes[i] == b'`' {
                if let Some(span_end) = skip_inline_code_span(self.bytes, i) {
                    let span = &self.text[i..span_end];
                    if let Some(&(_, sym_end, prev_idx)) = self.emitted_syms.last()
                        && self.out.len() == sym_end
                        && let Some(MaskedLink::Full(prev_full)) = self.targets.get_mut(prev_idx)
                    {
                        prev_full.push_str(span);
                    } else {
                        let code_start = self.out.len();
                        self.out.push_str(span);
                        self.emitted_code_spans.push((code_start, self.out.len()));
                    }
                    i = span_end;
                } else {
                    let ticks = self.bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    self.out.push_str(&self.text[i..i + ticks]);
                    i += ticks;
                }
                continue;
            }
            if self.bytes[i] == b'<'
                && let Some(end) = match_html_code_span(self.text, i)
            {
                self.push_or_coalesce_sym(self.text[i..end].to_owned());
                i = end;
                continue;
            }
            if self.bytes[i] == b']' && self.bytes.get(i + 1) == Some(&b'(') {
                if let Some(next_i) = self.try_mask_inline_link(i) {
                    i = next_i;
                    continue;
                }
            } else if self.bytes[i] == b']'
                && !self.ref_defs.is_empty()
                && let Some(next_i) = self.try_mask_ref_link(i)
            {
                i = next_i;
                continue;
            }
            let ch = self.text[i..].chars().next().unwrap_or(' ');
            match ch {
                '\n' => self.open_brackets.clear(),
                '[' => self.open_brackets.push(self.out.len()),
                ']' => {
                    let _ = self.open_brackets.pop();
                }
                _ => {}
            }
            self.out.push(ch);
            i += ch.len_utf8();
        }

        if self.targets.is_empty() && self.out == self.text {
            (Cow::Borrowed(self.text), self.targets)
        } else {
            (Cow::Owned(self.out), self.targets)
        }
    }
}

/// Match an HTML `<code...>...</code>` span case-insensitively starting at `start`.
fn match_html_code_span(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let bytes = rest.as_bytes();
    if bytes.len() < 13 || !bytes[..5].eq_ignore_ascii_case(b"<code") {
        return None;
    }
    if !matches!(bytes[5], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
        return None;
    }
    let open_end = rest.find('>')?;
    let body = &rest[open_end + 1..];
    let close_rel = body
        .as_bytes()
        .windows(7)
        .position(|w| w.eq_ignore_ascii_case(b"</code>"))?;
    Some(start + open_end + 1 + close_rel + 7)
}

fn contains_html_code_open(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(6).any(|w| {
        w[..5].eq_ignore_ascii_case(b"<code") && matches!(w[5], b'>' | b' ' | b'\t' | b'\r' | b'\n')
    })
}

/// Normalize a Markdown reference-link label per `CommonMark` §4.7 (case-insensitive, collapsed spaces).
fn normalize_ref_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut prev_ws = false;
    for ch in label.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_ws = false;
        }
    }
    out
}

/// Returns `true` when `dest` is a clickable link target (`https://`, `http://`, `file://`,
/// `command:`, `mailto:`, root/relative paths, fragments, or `.html` pages with optional `#`/`?`).
fn is_resolvable_link_dest(dest: &str) -> bool {
    if dest.starts_with("https://")
        || dest.starts_with("http://")
        || dest.starts_with("file://")
        || dest.starts_with("command:")
        || dest.starts_with("mailto:")
        || dest.starts_with('/')
        || dest.starts_with('#')
        || dest.starts_with("./")
        || dest.starts_with("../")
    {
        return true;
    }
    let path_part = dest.split_once(['#', '?']).map_or(dest, |(base, _)| base);
    Path::new(path_part)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
}

/// Parse a Markdown reference link definition `[label]: destination` (supporting web URLs,
/// `file://` / `command:` LSP URIs, angle-bracket URLs, relative/root paths, balanced `[...]`
/// inside backtick code spans, and Rustdoc intra-doc paths such as `crate::sync::Arc`).
fn parse_ref_link_def(trimmed: &str) -> Option<(&str, &str)> {
    let bytes = trimmed.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut i = 1_usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = skip_backtick_run_or_span(bytes, i);
            continue;
        }
        if bytes[i] == b'[' {
            return None;
        }
        if bytes[i] == b']' {
            if bytes.get(i + 1) != Some(&b':') {
                return None;
            }
            let label = &trimmed[1..i];
            if label.is_empty() {
                return None;
            }
            let after = &trimmed[i + 2..];
            let dest_part = after.trim_start();
            let (clean_dest, rest_after_dest, is_angle) =
                if let Some(after_lt) = dest_part.strip_prefix('<') {
                    let close = after_lt.find('>')?;
                    let inner = &after_lt[..close];
                    if inner.contains(['<', '\n', '\r']) {
                        return None;
                    }
                    (inner, &after_lt[close + 1..], true)
                } else {
                    let end = dest_part
                        .find(char::is_whitespace)
                        .unwrap_or(dest_part.len());
                    (&dest_part[..end], &dest_part[end..], false)
                };
            let tail = rest_after_dest.trim();
            let valid_tail = tail.is_empty()
                || (tail.len() >= 2
                    && ((tail.starts_with('"')
                        && tail.ends_with('"')
                        && !tail[1..tail.len() - 1].contains('"'))
                        || (tail.starts_with('\'')
                            && tail.ends_with('\'')
                            && !tail[1..tail.len() - 1].contains('\''))
                        || (tail.starts_with('(')
                            && tail.ends_with(')')
                            && !tail[1..tail.len() - 1].contains(['(', ')']))));
            let valid_dest = valid_tail
                && !clean_dest.is_empty()
                && (is_resolvable_link_dest(clean_dest) || clean_dest.contains("::") || is_angle);
            return valid_dest.then_some((label, clean_dest));
        }
        i += 1;
    }
    None
}

/// Pre-scan non-fenced, non-indented lines of hover Markdown to collect `[label]: url` definitions
/// so shortcut/collapsed/full reference links (`[memory fences]`, ``[`Arc`]``) can be resolved
/// inline before translation.
fn collect_ref_link_defs(markdown: &str) -> HashMap<String, String> {
    if !markdown.contains("]:") {
        return HashMap::new();
    }
    let mut defs = HashMap::new();
    let mut active_fence: Option<(char, usize)> = None;
    for line in split_lines_all_eols(markdown) {
        if let Some((fc, fl)) = active_fence {
            if is_closing_fence(line, fc, fl) {
                active_fence = None;
            }
            continue;
        }
        if is_indented_code_line(line) {
            continue;
        }
        if let Some(fence) = opening_fence(line) {
            active_fence = Some(fence);
            continue;
        }
        if let Some((label, clean_dest)) = parse_ref_link_def(line.trim()) {
            defs.entry(normalize_ref_label(label))
                .or_insert_with(|| clean_dest.to_owned());
        }
    }
    defs
}

/// Returns `true` for Markdown reference link definitions like `[task]: https://...`.
fn is_ref_link_def(trimmed: &str) -> bool {
    parse_ref_link_def(trimmed).is_some()
}

/// Mask inline Markdown links and HTML `<code>...</code>` blocks without external reference defs.
#[cfg(test)]
fn mask_markdown_links(text: &str) -> (Cow<'_, str>, Vec<MaskedLink>) {
    mask_markdown_links_with_refs(text, &HashMap::new())
}

/// Mask inline Markdown links, resolved reference links (`[memory fences]`, ``[`Arc`]``), and
/// HTML `<code...>...</code>` blocks. Returns `Cow::Borrowed` when nothing needs masking.
fn mask_markdown_links_with_refs<'a>(
    text: &'a str,
    ref_defs: &HashMap<String, String>,
) -> (Cow<'a, str>, Vec<MaskedLink>) {
    let may_have_link = text.contains("](") || (!ref_defs.is_empty() && text.contains(']'));
    if !may_have_link && !contains_html_code_open(text) {
        return (Cow::Borrowed(text), Vec::new());
    }
    LinkMasker::new(text, ref_defs).run()
}

fn find_ref_close_bracket(bytes: &[u8], ref_start: usize) -> Option<usize> {
    let mut j = ref_start;
    while j < bytes.len() {
        match bytes[j] {
            b'`' => {
                if let Some(end) = skip_inline_code_span(bytes, j)
                    && !bytes[j..end].contains(&b'\n')
                {
                    j = end;
                } else {
                    return None;
                }
            }
            b'\n' | b'[' => return None,
            b']' => return Some(j),
            _ => j += 1,
        }
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn parse_placeholder_index<'a>(s: &'a str, prefix: &str) -> Option<(usize, &'a str)> {
    let mut cur = s.strip_prefix(prefix)?;
    if let Some(after_space) = cur.strip_prefix(' ') {
        cur = after_space;
    }
    let digits_len = cur.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let idx = cur[..digits_len].parse::<usize>().ok()?;
    let rest = &cur[digits_len..];
    if rest.as_bytes().first().copied().is_some_and(is_ident_byte) {
        return None;
    }
    Some((idx, rest))
}

/// Parse `]` (optional when MT drops it) followed by `(` or fullwidth `（`, optional backticks/spaces,
/// `LNK{idx}` (allowing optional single space after `LNK`), and matching `)` or `）`.
/// Returns `(had_bracket, target_index, end_byte_offset)` on match.
fn match_link_placeholder(text: &str, pos: usize) -> Option<(bool, usize, usize)> {
    let rest = &text[pos..];
    let (had_bracket, mut cur) = if let Some(after) = rest
        .strip_prefix(']')
        .or_else(|| rest.strip_prefix('］'))
        .or_else(|| rest.strip_prefix('】'))
    {
        (true, after)
    } else if rest.starts_with('(') || rest.starts_with('（') {
        (false, rest)
    } else {
        return None;
    };

    cur = cur.trim_start();
    cur = cur.strip_prefix('(').or_else(|| cur.strip_prefix('（'))?;
    cur = cur.trim_start();
    if let Some(after) = cur.strip_prefix('`') {
        cur = after.trim_start();
    }
    let (idx, mut cur) = parse_placeholder_index(cur, "LNK")?;
    cur = cur.trim_start();
    if let Some(after) = cur.strip_prefix('`') {
        cur = after.trim_start();
    }
    cur = cur.strip_prefix(')').or_else(|| cur.strip_prefix('）'))?;

    let consumed = rest.len() - cur.len();
    Some((had_bracket, idx, pos + consumed))
}

/// Locate the most recent unmatched opening `[`, `［`, or `【` on the current line of `out`,
/// ignoring brackets inside inline code spans and respecting balanced nested pairs.
fn find_unclosed_open_bracket(out: &str) -> Option<(usize, usize)> {
    let line_start = out.rfind('\n').map_or(0, |p| p + 1);
    let line = &out[line_start..];
    let bytes = line.as_bytes();
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            i = skip_backtick_run_or_span(bytes, i);
            continue;
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        match ch {
            '[' | '［' | '【' => stack.push((line_start + i, ch.len_utf8())),
            ']' | '］' | '】' => {
                stack.pop();
            }
            _ => {}
        }
        i += ch.len_utf8();
    }
    stack.pop()
}

fn has_unmatched_single_backtick(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0_usize;
    let mut single_runs = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if len == 1 {
                single_runs += 1;
            }
            i += len;
        } else {
            i += 1;
        }
    }
    single_runs % 2 == 1
}

/// Match `` `{prefix}{idx}` `` (tolerating spaces inside backticks and an optional single space
/// between `prefix` and digits), single-sided orphaned-backtick forms, or bare `{prefix}{idx}`
/// with strict left & right word boundaries (`!is_ascii_alphanumeric() && b != b'_'`).
fn match_prefixed_placeholder(text: &str, pos: usize, prefix: &str) -> Option<(usize, usize)> {
    let rest = &text[pos..];
    let has_open_tick = rest.starts_with('`');
    let prev_is_tick = pos > 0 && text.as_bytes()[pos - 1] == b'`';
    if !has_open_tick && pos > 0 && is_ident_byte(text.as_bytes()[pos - 1]) {
        return None;
    }

    let cur = if has_open_tick {
        rest[1..].trim_start()
    } else {
        rest
    };
    let (idx, mut cur) = parse_placeholder_index(cur, prefix)?;

    if has_open_tick {
        let trimmed_after = cur.trim_start();
        if !trimmed_after.starts_with("``")
            && let Some(after) = trimmed_after.strip_prefix('`')
        {
            cur = after;
        } else {
            if prev_is_tick {
                return None;
            }
            // If another backtick closes later on the same line (e.g. `` `SYM0 + 1` ``),
            // refuse to consume the opening backtick so the next step matches bare `SYM0`
            // without stranding the closing backtick.
            let line_tail = cur.split('\n').next().unwrap_or("");
            if has_unmatched_single_backtick(line_tail) {
                return None;
            }
        }
    } else if cur.starts_with('`') && !cur.starts_with("``") {
        let line_start = text[..pos].rfind('\n').map_or(0, |p| p + 1);
        let line_tail = cur.split('\n').next().unwrap_or("");
        let left_balanced = !has_unmatched_single_backtick(&text[line_start..pos]);
        let right_orphaned = has_unmatched_single_backtick(line_tail)
            || skip_inline_code_span(line_tail.as_bytes(), 0)
                .is_none_or(|end| is_suspicious_backtick_span(&line_tail[1..end - 1]));
        if left_balanced && right_orphaned {
            cur = &cur[1..];
        }
    }
    let consumed = rest.len() - cur.len();
    Some((idx, pos + consumed))
}

/// Restore original link targets, full code-symbol links, and `<code>` spans.
/// Returns `Cow::Borrowed` with zero allocation when no placeholder matches.
fn restore_markdown_links<'a>(text: &'a str, targets: &[MaskedLink]) -> Cow<'a, str> {
    if targets.is_empty() || (!text.contains("SYM") && !text.contains("LNK")) {
        return Cow::Borrowed(text);
    }
    let mut out: Option<String> = None;
    let mut last = 0_usize;
    let mut i = 0_usize;

    while i < text.len() {
        if let Some((idx, end)) = match_prefixed_placeholder(text, i, "SYM")
            && let Some(MaskedLink::Full(full)) = targets.get(idx)
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 32));
            buf.push_str(&text[last..i]);
            buf.push_str(full);
            last = end;
            i = end;
            continue;
        }
        if let Some((had_bracket, idx, end)) = match_link_placeholder(text, i)
            && let Some(MaskedLink::Target { label, target }) = targets.get(idx)
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 32));
            buf.push_str(&text[last..i]);
            if had_bracket && let Some((open_pos, open_len)) = find_unclosed_open_bracket(buf) {
                let translated_label = buf[open_pos + open_len..].trim().to_owned();
                buf.truncate(open_pos);
                let final_label = if translated_label.is_empty() {
                    label.as_str()
                } else {
                    translated_label.as_str()
                };
                if !final_label.is_empty() {
                    buf.push('[');
                    buf.push_str(final_label);
                    buf.push_str("](");
                    buf.push_str(target);
                    buf.push(')');
                }
            } else if !had_bracket && buf.ends_with(' ') {
                buf.pop();
            }
            last = end;
            i = end;
            continue;
        }
        if let Some((idx, end)) = match_prefixed_placeholder(text, i, "LNK")
            && let Some(MaskedLink::Target { target, .. }) = targets.get(idx)
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len() + 32));
            buf.push_str(&text[last..i]);
            let trimmed_len = buf.trim_end_matches(' ').len();
            let tail = &buf[..trimmed_len];
            if let Some(close_ch) = tail.chars().next_back()
                && matches!(close_ch, ']' | '］' | '】')
            {
                let without_close = &tail[..tail.len() - close_ch.len_utf8()];
                if let Some((open_pos, open_len)) = find_unclosed_open_bracket(without_close) {
                    let clean_label = without_close[open_pos + open_len..].trim().to_owned();
                    if !clean_label.is_empty() {
                        buf.truncate(open_pos);
                        buf.push('[');
                        buf.push_str(&clean_label);
                        buf.push_str("](");
                        buf.push_str(target);
                        buf.push(')');
                        last = end;
                        i = end;
                        continue;
                    }
                }
            }
            // Drop stray bare `LNK{idx}` without creating double spaces.
            let mut next_last = end;
            if buf.ends_with(' ') && text[end..].starts_with(' ') {
                buf.pop();
            } else if buf.is_empty() && text[end..].starts_with(' ') {
                next_last = end + 1;
            }
            last = next_last;
            i = next_last;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[last..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

fn contains_markdown_link_or_code_tag(inner: &str) -> bool {
    inner.contains("](http")
        || inner.contains("](file:")
        || inner.contains("](command:")
        || inner.contains("](mailto:")
        || inner.contains("](./")
        || inner.contains("](../")
        || inner.contains("](#")
        || inner.contains("](/")
        || inner.contains(".html)")
        || inner.contains(".html#")
        || inner.contains(".html?")
        || contains_html_code_open(inner)
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            u32::from(c),
            0x4E00..=0x9FFF
                | 0x3400..=0x4DBF
                | 0x3000..=0x303F
                | 0x3040..=0x30FF
                | 0xAC00..=0xD7AF
                | 0xFF00..=0xFFEF
        )
    })
}

fn is_quoted_literal(inner: &str) -> bool {
    let trimmed = inner.trim();
    for quote in ['"', '\''] {
        if let Some(body) = trimmed
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
            && !body.contains(quote)
        {
            return true;
        }
    }
    false
}

fn is_suspicious_backtick_span(inner: &str) -> bool {
    contains_markdown_link_or_code_tag(inner)
        || (!inner.is_empty() && !is_quoted_literal(inner) && contains_cjk(inner))
}

/// Remove orphaned single backticks left by MT so dropped or mismatched backticks never swallow
/// subsequent CJK prose, Markdown links, or HTML `<code>` tags into a broken inline code span.
/// Preserves legitimate quoted literals such as `` `"你好"` `` and returns `Cow::Borrowed` when
/// all backtick runs are already balanced and valid.
fn find_valid_closing_run(text: &str, runs: &[(usize, usize)], idx: usize) -> Option<usize> {
    let (open_pos, open_len) = runs[idx];
    let (close_k, &(close_pos, _)) = runs
        .iter()
        .enumerate()
        .skip(idx + 1)
        .find(|&(_, &(_, len))| len == open_len)?;
    let inner = &text[open_pos + open_len..close_pos];
    if open_len == 1 && is_suspicious_backtick_span(inner) {
        return None;
    }
    Some(close_k)
}

fn sanitize_unbalanced_backticks(text: &str) -> Cow<'_, str> {
    if !text.contains('`') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            runs.push((i, len));
            i += len;
        } else {
            i += 1;
        }
    }

    // Fast path: check if every run pairs cleanly and no single-backtick span is suspicious.
    let mut idx = 0;
    let mut balanced = true;
    while idx < runs.len() {
        let Some(close_k) = find_valid_closing_run(text, &runs, idx) else {
            balanced = false;
            break;
        };
        idx = close_k + 1;
    }
    if balanced {
        return Cow::Borrowed(text);
    }

    // Repair pass: pair matching runs, skipping orphaned single backticks whose naive span
    // would swallow CJK prose, Markdown links, or HTML `<code>` tags.
    let mut keep = vec![false; runs.len()];
    let mut idx = 0;
    while idx < runs.len() {
        let Some(close_k) = find_valid_closing_run(text, &runs, idx) else {
            idx += 1;
            continue;
        };
        keep[idx..=close_k].fill(true);
        idx = close_k + 1;
    }

    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (r_idx, &(pos, len)) in runs.iter().enumerate() {
        if !keep[r_idx] {
            out.push_str(&text[last..pos]);
            last = pos + len;
        }
    }
    out.push_str(&text[last..]);
    Cow::Owned(out)
}

fn is_indented_code_line(line: &str) -> bool {
    let mut col = 0_usize;
    for ch in line.chars() {
        match ch {
            ' ' => col += 1,
            '\t' => col += 4 - (col % 4),
            _ => break,
        }
        if col >= 4 {
            return true;
        }
    }
    false
}

fn is_setext_h1_underline(trimmed: &str) -> bool {
    !trimmed.is_empty() && trimmed.bytes().all(|b| b == b'=')
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(marker) = chars.next() else {
        return false;
    };
    if !matches!(marker, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1_usize;
    for ch in chars {
        if ch != marker {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn is_table_row(trimmed: &str) -> bool {
    trimmed.len() >= 2 && trimmed.starts_with('|') && trimmed.ends_with('|')
}

fn is_gfm_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut saw_cell = false;
    for raw_cell in inner.split('|') {
        let cell = raw_cell.trim();
        let core = cell.strip_prefix(':').unwrap_or(cell);
        let core = core.strip_suffix(':').unwrap_or(core);
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return false;
        }
        saw_cell = true;
    }
    saw_cell
}

fn list_marker_len(trimmed: &str) -> Option<usize> {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        Some(2)
    } else {
        ordered_list_prefix_len(trimmed)
    }
}

fn is_list_item(trimmed: &str) -> bool {
    list_marker_len(trimmed).is_some()
}

/// Strip one or more Markdown blockquote markers (including spaceless `>text` and nested `> > text`).
fn strip_blockquote_prefix_with_depth(line: &str) -> Option<(&str, &str, usize)> {
    let (prefix, rest, depth) = strip_blockquote_markers(line, usize::MAX);
    (depth > 0).then_some((prefix, rest, depth))
}

fn split_list_prefix(line: &str) -> Option<(&str, &str)> {
    let leading_ws = line.len() - line.trim_start_matches([' ', '\t']).len();
    let trimmed = &line[leading_ws..];
    let marker_len = list_marker_len(trimmed)?;
    let prefix_len = leading_ws + marker_len;
    Some((&line[..prefix_len], line[prefix_len..].trim()))
}

fn is_clangd_signature_heading(trimmed: &str) -> bool {
    const CLANGD_PREFIXES: [&str; 23] = [
        "function ",
        "instance-method ",
        "static-method ",
        "method ",
        "class ",
        "struct ",
        "union ",
        "enum ",
        "enum-constant ",
        "variable ",
        "local-variable ",
        "field ",
        "static-field ",
        "parameter ",
        "macro ",
        "namespace ",
        "type-alias ",
        "typedef ",
        "concept ",
        "template-param ",
        "constructor ",
        "destructor ",
        "conversion-operator ",
    ];
    let Some(rest) = trimmed.strip_prefix("### ") else {
        return false;
    };
    CLANGD_PREFIXES.iter().any(|p| rest.starts_with(p))
}

fn longest_backtick_run(s: &str) -> usize {
    let mut max_run = 0_usize;
    let mut cur = 0_usize;
    for b in s.bytes() {
        if b == b'`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    max_run
}

fn push_fenced_code(out: &mut String, lang: &str, val: &str) {
    let fence_len = longest_backtick_run(val).max(2) + 1;
    for _ in 0..fence_len {
        out.push('`');
    }
    out.push_str(lang);
    out.push('\n');
    out.push_str(val);
    out.push('\n');
    for _ in 0..fence_len {
        out.push('`');
    }
}

fn push_marked_string(out: &mut String, map: &serde_json::Map<String, Value>) {
    let Some(val) = map.get("value").and_then(Value::as_str) else {
        return;
    };
    if val.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    if let Some(lang) = map.get("language").and_then(Value::as_str) {
        push_fenced_code(out, lang, val);
    } else {
        out.push_str(val);
    }
}

fn extract_hover_markdown(result: &Value) -> Option<Cow<'_, str>> {
    let contents = result.get("contents")?;
    match contents {
        Value::Object(map) => {
            let val = map.get("value").and_then(Value::as_str)?;
            Some(
                map.get("language")
                    .and_then(Value::as_str)
                    .map_or(Cow::Borrowed(val), |lang| {
                        let mut fenced = String::with_capacity(val.len() + lang.len() + 10);
                        push_fenced_code(&mut fenced, lang, val);
                        Cow::Owned(fenced)
                    }),
            )
        }
        Value::String(s) => Some(Cow::Borrowed(s)),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                match item {
                    Value::String(s) if !s.is_empty() => {
                        if !out.is_empty() {
                            out.push_str("\n\n");
                        }
                        out.push_str(s);
                    }
                    Value::Object(map) => push_marked_string(&mut out, map),
                    _ => {}
                }
            }
            (!out.is_empty()).then_some(Cow::Owned(out))
        }
        _ => None,
    }
}

fn set_hover_markdown(result: &mut Value, markdown: String) -> bool {
    let Some(contents) = result.get_mut("contents") else {
        return false;
    };
    match contents {
        Value::Object(map) => {
            let is_plaintext = map.get("kind").and_then(Value::as_str) == Some("plaintext");
            map.remove("language");
            if !is_plaintext {
                map.insert("kind".to_owned(), Value::String("markdown".to_owned()));
            }
            map.insert("value".to_owned(), Value::String(markdown));
            true
        }
        Value::String(_) | Value::Array(_) => {
            *contents = serde_json::json!({
                "kind": "markdown",
                "value": markdown,
            });
            true
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "intercept_tests.rs"]
mod tests;
