//! Hover and diagnostic interception/translation logic for `rstrans-lsp proxy`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use dashmap::DashMap;
use rstrans_engine::TranslationEngine;
use rstrans_engine::pipeline::{BatchTranslateRequest, SkipTargetLang};
use rstrans_engine::providers::TranslateMode;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigPaths, ZedConfig, load_config_from_paths};
use crate::features::{
    fix_cjk_markdown_emphasis, format_hover_markdown, normalize_cjk_translation_punctuation,
    ordered_list_prefix_len,
};

/// Compact typed key for JSON-RPC `id` (`number` or `string`), avoiding heap allocation
/// for the common numeric ID case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RpcId {
    /// Signed 64-bit JSON-RPC numeric ID.
    Num(i64),
    /// String JSON-RPC ID.
    Str(String),
}

impl RpcId {
    /// Parse a JSON-RPC `id` value into an [`RpcId`].
    pub fn from_json(id: &Value) -> Option<Self> {
        match id {
            Value::Number(n) => n.as_i64().map(Self::Num),
            Value::String(s) => Some(Self::Str(s.clone())),
            _ => None,
        }
    }
}

/// Span + message mapping stored per document URI for zero-allocation Quick Fix restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagRestoreEntry {
    pub range: (u32, u32, u32, u32),
    pub translated_message: String,
    pub original_message: String,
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

/// Shared state for proxy interception (event-driven hot-reloaded config, pending hover
/// cancellations, per-URI diagnostic restore entries, and per-URI diagnostic generation counter).
pub struct ProxyInterceptor {
    pub engine: TranslationEngine,
    config: RwLock<Arc<ZedConfig>>,
    config_paths: RwLock<Option<ConfigPaths>>,
    pub(crate) initialized_seen: AtomicBool,
    pub hover_cancels: DashMap<RpcId, Arc<CancellationToken>>,
    pub diag_originals: DashMap<String, Vec<DiagRestoreEntry>>,
    pub diag_generations: DashMap<String, u64>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ProxyInterceptor>();
};

impl ProxyInterceptor {
    /// Create a new interceptor backed by the shared translation engine and config.
    pub fn new(engine: TranslationEngine, config: ZedConfig) -> Self {
        Self {
            engine,
            config: RwLock::new(Arc::new(config)),
            config_paths: RwLock::new(None),
            initialized_seen: AtomicBool::new(false),
            hover_cancels: DashMap::new(),
            diag_originals: DashMap::new(),
            diag_generations: DashMap::new(),
        }
    }

    /// Create an interceptor bound to explicit `ConfigPaths` for event-driven hot-reload on
    /// `initialize` and `workspace/didChangeConfiguration`.
    pub fn with_config_paths(
        engine: TranslationEngine,
        config: ZedConfig,
        paths: ConfigPaths,
    ) -> Self {
        Self {
            engine,
            config: RwLock::new(Arc::new(config)),
            config_paths: RwLock::new(Some(paths)),
            initialized_seen: AtomicBool::new(false),
            hover_cancels: DashMap::new(),
            diag_originals: DashMap::new(),
            diag_generations: DashMap::new(),
        }
    }

    /// Cheap O(1) atomic-refcount snapshot of the active proxy configuration.
    pub fn current_config(&self) -> Arc<ZedConfig> {
        Arc::clone(
            &self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Bind the workspace root discovered from LSP `initialize` and reload project-level config.
    pub fn set_workspace_root(&self, root: &Path) {
        *self
            .config_paths
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(ConfigPaths::discover(Some(root)));
        self.reload_config();
    }

    /// Reload configuration from the active `ConfigPaths` in place without restarting the
    /// proxied language server (triggered by LSP `initialize` / `workspace/didChangeConfiguration`).
    pub fn reload_config(&self) -> bool {
        let Some(paths) = self
            .config_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return false;
        };

        match load_config_from_paths(&paths)
            .and_then(|(cfg, source)| Ok((cfg.to_runtime_config()?, cfg, source)))
        {
            Ok((runtime_cfg, cfg, source)) => {
                if let Err(err) = self.engine.update_config(runtime_cfg) {
                    tracing::warn!(error = %err, "proxy hot-reload rejected by engine; keeping previous config");
                    return false;
                }
                *self
                    .config
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(cfg);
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
    pub async fn translate_hover_response(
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
        let segments = split_hover_markdown(&original_md, cfg.proxy.strip_clangd_heading);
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

        let skip = SkipTargetLang::from(cfg.languages.skip_if_target_lang);
        let timeout = Duration::from_millis(cfg.proxy.hover_timeout_ms.max(100));

        // Detached batch task: on timeout, continues in the background so every paragraph warms
        // the shared SQLite/L1 cache for subsequent hovers.
        let engine = self.engine.clone();
        let task = tokio::spawn(async move {
            let req = BatchTranslateRequest {
                items,
                source_lang: None,
                target_lang: None,
                skip_target_lang: skip,
                mode: TranslateMode::Standard,
            };
            engine.translate_batch(req, cancel).await
        });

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

        let translated_md = reassemble_hover_markdown(&segments, &batch.items)?;
        let patched = format_hover_markdown(
            &original_md,
            Cow::Owned(translated_md),
            cfg.proxy.hover_content_mode,
        );
        if set_hover_markdown(result, patched) {
            Some(response)
        } else {
            None
        }
    }

    /// Spawn phase-2 asynchronous translation for a `textDocument/publishDiagnostics` notification
    /// after phase-1 has already forwarded the original bytes with zero latency.
    pub fn spawn_diagnostics_translation(
        self: &Arc<Self>,
        mut notification: Value,
        to_client: mpsc::Sender<Vec<u8>>,
    ) {
        let Some(params) = notification.get("params") else {
            return;
        };
        let Some(uri_str) = params.get("uri").and_then(Value::as_str) else {
            return;
        };
        let Some(diags) = params.get("diagnostics").and_then(Value::as_array) else {
            return;
        };

        // ALWAYS bump generation for this URI first — even when `diags` is empty or translation
        // was toggled off — so an earlier in-flight task can never resurrect stale diagnostics.
        let generation = self.diag_generations.get_mut(uri_str).map_or_else(
            || {
                let mut entry = self.diag_generations.entry(uri_str.to_owned()).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            },
            |mut existing| {
                *existing = existing.saturating_add(1);
                *existing
            },
        );

        let cfg = self.current_config();
        if !cfg.proxy.translate_diagnostics || diags.is_empty() {
            self.diag_originals.remove(uri_str);
            return;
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
            return;
        }

        let this = Arc::clone(self);
        tokio::spawn(async move {
            let skip = SkipTargetLang::from(this.current_config().languages.skip_if_target_lang);
            let req = BatchTranslateRequest {
                items: messages,
                source_lang: None,
                target_lang: None,
                skip_target_lang: skip,
                mode: TranslateMode::Standard,
            };
            let Ok(batch) = this
                .engine
                .translate_batch(req, CancellationToken::new())
                .await
            else {
                return;
            };

            // Drop stale results if newer diagnostics (including an empty clear) arrived.
            if this.diag_generations.get(&uri).map(|g| *g) != Some(generation) {
                return;
            }

            if this.apply_translated_diagnostics(&uri, &mut notification, &indices, batch.items)
                && let Ok(payload) = serde_json::to_vec(&notification)
            {
                let _ = to_client.send(payload).await;
            }
        });
    }

    fn apply_translated_diagnostics(
        &self,
        uri: &str,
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
            let Some(orig_msg) = diag
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            if item.skipped || item.text.trim().is_empty() || item.text.trim() == orig_msg.trim() {
                continue;
            }
            let cleaned_text = normalize_cjk_translation_punctuation(&item.text);
            let combined = format!("{orig_msg}\n{cleaned_text}");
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

        if entries.is_empty() {
            self.diag_originals.remove(uri);
        } else {
            if self.diag_originals.len() > 512 {
                self.diag_originals.clear();
            }
            self.diag_originals.insert(uri.to_owned(), entries);
        }
        changed
    }

    /// Restore original English diagnostic messages in an uplink `textDocument/codeAction` request
    /// so backend Quick Fixes (`clangd`, `gopls`, `rust-analyzer`) never fail due to translated text.
    pub fn restore_code_action_diagnostics(&self, req: &mut Value) -> bool {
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
        // Zero-allocation `&str` lookup into per-URI restore entries.
        let Some(entries_guard) = self.diag_originals.get(uri) else {
            return false;
        };
        let Some(diags) = params
            .get_mut("context")
            .and_then(|c| c.get_mut("diagnostics"))
            .and_then(Value::as_array_mut)
        else {
            return false;
        };

        let entries = entries_guard.value();
        let mut modified = false;
        for diag in diags {
            let Some(range) = diag_range_tuple(diag) else {
                continue;
            };
            let Some(msg) = diag.get("message").and_then(Value::as_str) else {
                continue;
            };
            if let Some(entry) = entries
                .iter()
                .find(|e| e.range == range && e.translated_message == msg)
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

fn diag_range_tuple(diag: &Value) -> Option<(u32, u32, u32, u32)> {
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
fn split_hover_markdown(markdown: &str, strip_clangd_heading: bool) -> Vec<HoverSegment> {
    let mut splitter = HoverSplitter::new(collect_ref_link_defs(markdown), strip_clangd_heading);
    for raw_line in markdown.split('\n') {
        splitter.push_line(raw_line.strip_suffix('\r').unwrap_or(raw_line));
    }
    splitter.finish()
}

struct HoverSplitter<'a> {
    ref_defs: HashMap<String, String>,
    strip_clangd_heading: bool,
    segments: Vec<HoverSegment>,
    active_fence: Option<(char, usize, Vec<&'a str>)>,
    verbatim_lines: Vec<&'a str>,
    prose_prefix: &'a str,
    prose_lines: Vec<&'a str>,
    prev_blank: bool,
}

impl<'a> HoverSplitter<'a> {
    fn new(ref_defs: HashMap<String, String>, strip_clangd_heading: bool) -> Self {
        Self {
            ref_defs,
            strip_clangd_heading,
            segments: Vec::new(),
            active_fence: None,
            verbatim_lines: Vec::new(),
            prose_prefix: "",
            prose_lines: Vec::new(),
            prev_blank: true,
        }
    }

    fn flush_verbatim(&mut self) {
        flush_verbatim(&mut self.verbatim_lines, &mut self.segments);
    }

    fn flush_prose(&mut self) {
        flush_prose(
            &mut self.prose_prefix,
            &mut self.prose_lines,
            &self.ref_defs,
            &mut self.segments,
        );
    }

    fn push_line(&mut self, line: &'a str) {
        let trimmed = line.trim();

        if let Some((fence_char, fence_len, ref mut buf)) = self.active_fence {
            buf.push(line);
            if is_closing_fence(trimmed, fence_char, fence_len) {
                let block = buf.join("\n");
                self.active_fence = None;
                self.segments.push(HoverSegment::Verbatim(block));
                self.prev_blank = true;
            }
            return;
        }

        if let Some((fence_char, fence_len)) = opening_fence(trimmed) {
            self.flush_verbatim();
            self.flush_prose();
            self.active_fence = Some((fence_char, fence_len, vec![line]));
            self.prev_blank = false;
            return;
        }

        if trimmed.is_empty() || trimmed == ">" {
            self.flush_verbatim();
            self.flush_prose();
            self.prev_blank = true;
            return;
        }

        if is_table_row(trimmed) {
            self.flush_prose();
            self.verbatim_lines.push(line);
            self.prev_blank = false;
            return;
        }

        if is_indented_code_line(line)
            && !is_list_item(trimmed)
            && self.prose_lines.is_empty()
            && (self.prev_blank || !self.verbatim_lines.is_empty())
        {
            self.verbatim_lines.push(line);
            self.prev_blank = false;
            return;
        }
        self.flush_verbatim();

        if is_horizontal_rule(trimmed)
            || is_ref_link_def(trimmed)
            || (self.strip_clangd_heading && is_clangd_signature_heading(trimmed))
        {
            self.flush_prose();
            self.segments.push(HoverSegment::Verbatim(line.to_owned()));
            self.prev_blank = false;
            return;
        }

        if let Some((heading_prefix, heading_body)) = split_heading_prefix(trimmed) {
            self.flush_prose();
            let (masked_text, link_targets) =
                mask_markdown_links_with_refs(heading_body, &self.ref_defs);
            self.segments.push(HoverSegment::Prose {
                prefix: heading_prefix.to_owned(),
                sentences: vec![masked_text],
                link_targets,
            });
            self.prev_blank = false;
            return;
        }

        if let Some((block_prefix, body)) = split_list_or_quote_prefix(line) {
            let continues_blockquote = block_prefix.trim() == ">"
                && self.prose_prefix == block_prefix
                && !self.prose_lines.is_empty();
            if !continues_blockquote {
                self.flush_prose();
                self.prose_prefix = block_prefix;
            }
            if !body.is_empty() {
                self.prose_lines.push(body);
            }
            self.prev_blank = false;
            return;
        }

        self.prose_lines.push(trimmed);
        self.prev_blank = false;
    }

    fn finish(mut self) -> Vec<HoverSegment> {
        if let Some((_, _, buf)) = self.active_fence.take() {
            self.segments.push(HoverSegment::Verbatim(buf.join("\n")));
        }
        self.flush_verbatim();
        self.flush_prose();
        self.segments
    }
}

fn flush_verbatim(lines: &mut Vec<&str>, out: &mut Vec<HoverSegment>) {
    if !lines.is_empty() {
        out.push(HoverSegment::Verbatim(lines.join("\n")));
        lines.clear();
    }
}

fn flush_prose(
    prefix: &mut &str,
    lines: &mut Vec<&str>,
    ref_defs: &HashMap<String, String>,
    out: &mut Vec<HoverSegment>,
) {
    let taken_prefix = std::mem::take(prefix);
    if !lines.is_empty() {
        let joined = lines.join(" ");
        let (masked_text, link_targets) = mask_markdown_links_with_refs(&joined, ref_defs);
        let sentences = split_sentences_for_translation(&masked_text, !link_targets.is_empty());
        out.push(HoverSegment::Prose {
            prefix: taken_prefix.to_owned(),
            sentences,
            link_targets,
        });
        lines.clear();
    }
}

/// Reassemble translated prose blocks and verbatim code/signature/link blocks in exact order.
/// Returns `None` if no prose segment actually produced a translation change.
fn reassemble_hover_markdown(
    segments: &[HoverSegment],
    translated_items: &[rstrans_engine::pipeline::BatchTranslateItem],
) -> Option<String> {
    let mut item_iter = translated_items.iter();
    let mut any_changed = false;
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
                    out.push_str("\n\n");
                }
                out.push_str(raw);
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
                    let chosen = match item_iter.next() {
                        Some(item)
                            if !item.skipped
                                && !item.text.trim().is_empty()
                                && item.text.trim() != sentence.trim() =>
                        {
                            any_changed = true;
                            item.text.as_str()
                        }
                        _ => sentence.as_str(),
                    };
                    let links_restored = restore_markdown_links(chosen, link_targets);
                    let balanced = sanitize_unbalanced_backticks(&links_restored);
                    let restored = fix_cjk_markdown_emphasis(&balanced);
                    let piece = restored.trim();
                    if piece.is_empty() {
                        continue;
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
            }
        }
    }

    any_changed.then_some(out)
}

fn needs_sentence_join_space(prev: &str, next: &str) -> bool {
    let Some(last) = prev.chars().next_back() else {
        return false;
    };
    if matches!(
        last,
        '。' | '？' | '！' | '；' | '：' | '，' | '、' | '）' | '】' | '》' | '”'
    ) {
        return false;
    }
    if next
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '。' | '？' | '！' | '，' | '；' | '：'))
    {
        return false;
    }
    true
}

/// Split span-heavy or multi-sentence prose paragraphs into individual sentences so HTML-based
/// MT engines (`google2`) never reorder, drop, or duplicate `<span class="notranslate">` tags
/// across sentence boundaries. Short simple paragraphs stay intact for better MT context.
fn split_sentences_for_translation(masked_text: &str, has_links: bool) -> Vec<String> {
    let parts = split_sentences(masked_text);
    if parts.len() <= 1 {
        return vec![masked_text.to_owned()];
    }
    if has_links || masked_text.len() > 200 || count_inline_code_spans(masked_text) >= 3 {
        parts.into_iter().map(str::to_owned).collect()
    } else {
        vec![masked_text.to_owned()]
    }
}

fn count_inline_code_spans(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0_usize;
    let mut open_ticks = 0_usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if open_ticks == 0 {
                open_ticks = ticks;
            } else if ticks == open_ticks {
                open_ticks = 0;
                count += 1;
            }
            i += ticks;
            continue;
        }
        i += 1;
    }
    count
}

fn ends_with_abbreviation(prefix: &str) -> bool {
    const ABBREVS: [&str; 17] = [
        "e.g.", "i.e.", "etc.", "vs.", "cf.", "al.", "fig.", "no.", "dr.", "mr.", "mrs.", "ms.",
        "prof.", "inc.", "ltd.", "st.", "v.",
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
    let mut code_ticks = 0_usize;
    let mut bracket_depth = 0_usize;
    let mut paren_depth = 0_usize;
    let mut i = 0_usize;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if code_ticks == 0 {
                code_ticks = ticks;
            } else if ticks == code_ticks {
                code_ticks = 0;
            }
            i += ticks;
            continue;
        }
        if code_ticks == 0 {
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
                    if !(is_ellipsis || punct == b'.' && ends_with_abbreviation(&text[start..=i])) {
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
                            if let Some(next_ch) = text[next..].chars().next()
                                && (next_ch.is_ascii_uppercase()
                                    || matches!(next_ch, '`' | '[' | '*' | '_' | '"' | '“' | '\'')
                                    || (!next_ch.is_ascii() && next_ch.is_alphabetic()))
                            {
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
                _ => {}
            }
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

/// Check whether `label` is strictly a single inline code span (e.g. `` `Send` `` or `` ``Arc<T>`` ``)
/// with no surrounding prose text.
fn is_pure_code_span(label: &str) -> bool {
    let trimmed = label.trim();
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if ticks == 0 || trimmed.len() <= ticks * 2 {
        return false;
    }
    let after_open = &trimmed[ticks..];
    let bytes = after_open.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                return i + run == bytes.len();
            }
            i += run;
            continue;
        }
        i += 1;
    }
    false
}

/// Returns `true` for link labels that are pure code identifiers even without backticks
/// (e.g. `RefCell<T>`, `std::fmt::Error`, `make_mut`), while keeping English prose labels
/// (e.g. `Formatter struct`, `fill/alignment`, `trait`) translatable.
fn is_untranslatable_code_label(label: &str) -> bool {
    if is_pure_code_span(label) {
        return true;
    }
    let trimmed = label.trim();
    !trimmed.is_empty()
        && !trimmed.contains(char::is_whitespace)
        && (trimmed.contains("::")
            || (trimmed.contains('<') && trimmed.contains('>'))
            || trimmed.contains('_')
            || trimmed.chars().skip(1).any(char::is_uppercase))
}

/// If `out` ends with a complete single- or multi-backtick inline code span, return its start
/// byte offset so an immediately following `SYM` token can coalesce with it.
fn trailing_inline_code_start(out: &str) -> Option<usize> {
    let bytes = out.as_bytes();
    let end = bytes.len();
    if end < 3 || bytes[end - 1] != b'`' {
        return None;
    }
    let close_ticks = bytes.iter().rev().take_while(|&&b| b == b'`').count();
    let mut i = end - close_ticks;
    while i > 0 {
        if bytes[i - 1] == b'`' {
            let mut run_start = i - 1;
            while run_start > 0 && bytes[run_start - 1] == b'`' {
                run_start -= 1;
            }
            let run_len = i - run_start;
            if run_len == close_ticks {
                return (i < end - close_ticks).then_some(run_start);
            }
            i = run_start;
        } else if bytes[i - 1] == b'\n' {
            return None;
        } else {
            i -= 1;
        }
    }
    None
}

/// Emit or coalesce a `MaskedLink::Full` into `out` and `targets`.
fn push_or_coalesce_sym(
    out: &mut String,
    targets: &mut Vec<MaskedLink>,
    last_sym: &mut Option<(usize, usize)>,
    full: String,
) {
    if let Some((sym_end, prev_idx)) = *last_sym
        && out.len() == sym_end
        && let Some(MaskedLink::Full(prev_full)) = targets.get_mut(prev_idx)
    {
        prev_full.push_str(&full);
        return;
    }
    if let Some(code_start) = trailing_inline_code_start(out) {
        let mut combined = out[code_start..].to_owned();
        combined.push_str(&full);
        out.truncate(code_start);
        let idx = targets.len();
        targets.push(MaskedLink::Full(combined));
        let _ = write!(out, "`SYM{idx}`");
        *last_sym = Some((out.len(), idx));
        return;
    }
    let idx = targets.len();
    targets.push(MaskedLink::Full(full));
    let _ = write!(out, "`SYM{idx}`");
    *last_sym = Some((out.len(), idx));
}

fn find_inline_code_end(bytes: &[u8], start: usize, ticks: usize) -> Option<usize> {
    let mut j = start + ticks;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            j += run;
            if run == ticks {
                return Some(j);
            }
        } else {
            j += 1;
        }
    }
    None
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
/// `command:`, `mailto:`, root/relative paths, fragments, or `.html` pages).
fn is_resolvable_link_dest(dest: &str) -> bool {
    dest.starts_with("https://")
        || dest.starts_with("http://")
        || dest.starts_with("file://")
        || dest.starts_with("command:")
        || dest.starts_with("mailto:")
        || dest.starts_with('/')
        || dest.starts_with('#')
        || dest.starts_with("./")
        || dest.starts_with("../")
        || Path::new(dest)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
}

/// Parse a Markdown reference link definition `[label]: destination` (supporting web URLs,
/// `file://` / `command:` LSP URIs, angle-bracket URLs, relative/root paths, and Rustdoc
/// intra-doc paths such as `crate::sync::Arc`).
fn parse_ref_link_def(trimmed: &str) -> Option<(&str, &str)> {
    let rest = trimmed.strip_prefix('[')?;
    let (label, after) = rest.split_once("]:")?;
    if label.is_empty() || label.contains('[') {
        return None;
    }
    let dest_part = after.trim_start();
    let raw_dest = dest_part.split_whitespace().next()?;
    let clean_dest = raw_dest
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(raw_dest);
    let valid_dest = !clean_dest.is_empty()
        && (is_resolvable_link_dest(clean_dest)
            || clean_dest.contains("::")
            || raw_dest.starts_with('<'));
    valid_dest.then_some((label, clean_dest))
}

/// Pre-scan non-fenced lines of hover Markdown to collect `[label]: url` definitions so
/// shortcut/collapsed/full reference links (`[memory fences]`, ``[`Arc`]``) can be resolved
/// inline before translation (preventing translated labels like `[内存围栏]` from breaking).
fn collect_ref_link_defs(markdown: &str) -> HashMap<String, String> {
    let mut defs = HashMap::new();
    let mut active_fence: Option<(char, usize)> = None;
    for raw_line in markdown.split('\n') {
        let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if let Some((fc, fl)) = active_fence {
            if is_closing_fence(trimmed, fc, fl) {
                active_fence = None;
            }
            continue;
        }
        if let Some(fence) = opening_fence(trimmed) {
            active_fence = Some(fence);
            continue;
        }
        if let Some((label, clean_dest)) = parse_ref_link_def(trimmed) {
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
fn mask_markdown_links(text: &str) -> (String, Vec<MaskedLink>) {
    mask_markdown_links_with_refs(text, &HashMap::new())
}

/// Mask inline Markdown links, resolved reference links (`[memory fences]`, ``[`Arc`]``), and
/// HTML `<code>...</code>` blocks:
/// - Inline `<code>...</code>` (e.g. `<code>Arc\<[RefCell\<T>](url)\></code>`) -> `` `SYM{i}` ``
/// - Pure code-symbol links ``[`Send`](url)`` -> `` `SYM{i}` ``
/// - Immediately adjacent code spans and `SYM` tokens coalesce into ONE atomic `` `SYM{i}` ``
/// - Prose links ``[`oneshot` channel](url)`` or `[memory fences]` -> ``[label](`LNK{i}`)``
fn mask_markdown_links_with_refs(
    text: &str,
    ref_defs: &HashMap<String, String>,
) -> (String, Vec<MaskedLink>) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut targets = Vec::new();
    let mut last_sym: Option<(usize, usize)> = None;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(span_end) = find_inline_code_end(bytes, i, ticks) {
                let span = &text[i..span_end];
                if let Some((sym_end, prev_idx)) = last_sym
                    && out.len() == sym_end
                    && let Some(MaskedLink::Full(prev_full)) = targets.get_mut(prev_idx)
                {
                    prev_full.push_str(span);
                } else {
                    out.push_str(span);
                }
                i = span_end;
            } else {
                out.push_str(&text[i..i + ticks]);
                i += ticks;
            }
            continue;
        }
        if text[i..].starts_with("<code>")
            && let Some(rel_end) = text[i..].find("</code>")
        {
            let end = i + rel_end + "</code>".len();
            push_or_coalesce_sym(
                &mut out,
                &mut targets,
                &mut last_sym,
                text[i..end].to_owned(),
            );
            i = end;
            continue;
        }
        if bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            if let Some(next_i) =
                try_mask_inline_link(text, bytes, i, &mut out, &mut targets, &mut last_sym)
            {
                i = next_i;
                continue;
            }
        } else if bytes[i] == b']'
            && !ref_defs.is_empty()
            && let Some(next_i) = try_mask_ref_link(
                text,
                bytes,
                i,
                ref_defs,
                &mut out,
                &mut targets,
                &mut last_sym,
            )
        {
            i = next_i;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, targets)
}

fn try_mask_inline_link(
    text: &str,
    bytes: &[u8],
    bracket_pos: usize,
    out: &mut String,
    targets: &mut Vec<MaskedLink>,
    last_sym: &mut Option<(usize, usize)>,
) -> Option<usize> {
    let url_start = bracket_pos + 2;
    let mut depth = 1_usize;
    let mut j = url_start;
    while j < bytes.len() && depth > 0 {
        match bytes[j] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'\n' => break,
            _ => {}
        }
        j += 1;
    }
    if depth != 0 || j <= url_start + 1 {
        return None;
    }
    let target = &text[url_start..j - 1];
    if let Some(open_bracket) = out.rfind('[') {
        let label = &out[open_bracket + 1..];
        if !label.contains('\n') && !label.contains(']') {
            if is_untranslatable_code_label(label) {
                let full = format!("[{label}]({target})");
                out.truncate(open_bracket);
                push_or_coalesce_sym(out, targets, last_sym, full);
                return Some(j);
            }
            let orig_label = label.to_owned();
            let idx = targets.len();
            targets.push(MaskedLink::Target {
                label: orig_label,
                target: target.to_owned(),
            });
            let _ = write!(out, "](`LNK{idx}`)");
            return Some(j);
        }
    }
    let idx = targets.len();
    targets.push(MaskedLink::Target {
        label: String::new(),
        target: target.to_owned(),
    });
    let _ = write!(out, "](`LNK{idx}`)");
    Some(j)
}

/// Resolve shortcut (`[label]`), collapsed (`[label][]`), or full (`[label][ref]`) Markdown
/// reference links inline against `ref_defs` before translation.
fn try_mask_ref_link(
    text: &str,
    bytes: &[u8],
    bracket_pos: usize,
    ref_defs: &HashMap<String, String>,
    out: &mut String,
    targets: &mut Vec<MaskedLink>,
    last_sym: &mut Option<(usize, usize)>,
) -> Option<usize> {
    let open_bracket = out.rfind('[')?;
    let label = &out[open_bracket + 1..];
    if label.is_empty() || label.contains('\n') || label.contains(']') {
        return None;
    }
    // Check optional `[ref]` or `[]` immediately following `]`.
    let (lookup_key, end_pos) = if bytes.get(bracket_pos + 1) == Some(&b'[') {
        let ref_start = bracket_pos + 2;
        let rel_end = text[ref_start..].find(']')?;
        let ref_label = &text[ref_start..ref_start + rel_end];
        if ref_label.contains('\n') || ref_label.contains('[') {
            return None;
        }
        let key = if ref_label.is_empty() {
            normalize_ref_label(label)
        } else {
            normalize_ref_label(ref_label)
        };
        (key, ref_start + rel_end + 1)
    } else {
        (normalize_ref_label(label), bracket_pos + 1)
    };

    let dest = ref_defs.get(&lookup_key)?;
    if is_untranslatable_code_label(label) {
        let full = if is_resolvable_link_dest(dest) {
            format!("[{label}]({dest})")
        } else {
            // Unresolved intra-doc path (e.g. `crate::sync::mpmc`): keep shortcut ref intact.
            format!("[{label}]")
        };
        out.truncate(open_bracket);
        push_or_coalesce_sym(out, targets, last_sym, full);
        return Some(end_pos);
    }

    if is_resolvable_link_dest(dest) {
        let orig_label = label.to_owned();
        let idx = targets.len();
        targets.push(MaskedLink::Target {
            label: orig_label,
            target: dest.clone(),
        });
        let _ = write!(out, "](`LNK{idx}`)");
        return Some(end_pos);
    }
    None
}

/// Parse `]` (optional when MT drops it) followed by `(` or fullwidth `（`, optional backticks/spaces,
/// `LNK{idx}`, and matching `)` or `）`.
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
    cur = cur.strip_prefix("LNK")?;
    let digits_len = cur.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let idx = cur[..digits_len].parse::<usize>().ok()?;
    cur = cur[digits_len..].trim_start();
    if let Some(after) = cur.strip_prefix('`') {
        cur = after.trim_start();
    }
    cur = cur.strip_prefix(')').or_else(|| cur.strip_prefix('）'))?;

    let consumed = rest.len() - cur.len();
    Some((had_bracket, idx, pos + consumed))
}

/// Locate the most recent unclosed `[` or `［` on the current line of `out`.
fn find_unclosed_open_bracket(out: &str) -> Option<(usize, usize)> {
    let (open_pos, open_len) = out
        .rfind(['[', '［', '【'])
        .map(|pos| (pos, out[pos..].chars().next().map_or(1, char::len_utf8)))?;
    let label_slice = &out[open_pos + open_len..];
    if label_slice.contains('\n') || label_slice.contains([']', '］', '】']) {
        return None;
    }
    Some((open_pos, open_len))
}

/// Match `` `{prefix}{idx}` `` (tolerating spaces inside backticks), single-sided orphaned-backtick
/// forms, or bare `{prefix}{idx}` so MT backtick loss never leaves an unbalanced backtick behind.
fn match_prefixed_placeholder(text: &str, pos: usize, prefix: &str) -> Option<(usize, usize)> {
    let rest = &text[pos..];
    let has_open_tick = rest.starts_with('`');
    let mut cur = if has_open_tick {
        rest[1..].trim_start()
    } else {
        rest
    };
    cur = cur.strip_prefix(prefix)?;
    let digits_len = cur.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let idx = cur[..digits_len].parse::<usize>().ok()?;
    cur = &cur[digits_len..];
    if has_open_tick {
        if let Some(after) = cur.trim_start().strip_prefix('`') {
            cur = after;
        } else if cur
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        {
            return None;
        }
    } else if cur
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
    {
        return None;
    } else if let Some(after) = cur.strip_prefix('`') {
        // Consume immediately adjacent orphaned closing backtick (e.g. `SYM0\``).
        cur = after;
    }
    let consumed = rest.len() - cur.len();
    Some((idx, pos + consumed))
}

/// Restore original link targets, full code-symbol links, and `<code>` spans.
fn restore_markdown_links<'a>(text: &'a str, targets: &[MaskedLink]) -> Cow<'a, str> {
    if targets.is_empty() || (!text.contains("SYM") && !text.contains("LNK")) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut i = 0;
    while i < text.len() {
        if let Some((idx, end)) = match_prefixed_placeholder(text, i, "SYM")
            && let Some(MaskedLink::Full(full)) = targets.get(idx)
        {
            out.push_str(full);
            i = end;
            continue;
        }
        if let Some((had_bracket, idx, end)) = match_link_placeholder(text, i)
            && let Some(MaskedLink::Target { label, target }) = targets.get(idx)
        {
            if had_bracket && let Some((open_pos, open_len)) = find_unclosed_open_bracket(&out) {
                let translated_label = out[open_pos + open_len..].trim().to_owned();
                out.truncate(open_pos);
                let final_label = if translated_label.is_empty() {
                    label.as_str()
                } else {
                    translated_label.as_str()
                };
                if !final_label.is_empty() {
                    out.push('[');
                    out.push_str(final_label);
                    out.push_str("](");
                    out.push_str(target);
                    out.push(')');
                }
            } else if !had_bracket && out.ends_with(' ') {
                // MT dropped `[` and `]` leaving `Formatter结构体 (LNK0)` -> drop `(LNK0)`
                // cleanly instead of leaking a raw `(https://...)` URL into hover prose.
                out.pop();
            }
            i = end;
            continue;
        }
        if let Some((idx, end)) = match_prefixed_placeholder(text, i, "LNK")
            && let Some(entry) = targets.get(idx)
        {
            // If MT kept `[label]` but stripped `(` `)` around `LNK{idx}`, reattach `(target)`
            // so `[内存围栏] LNK0` becomes a valid clickable `[内存围栏](url)` link.
            if let MaskedLink::Target { target, .. } = entry {
                let trimmed_len = out.trim_end_matches(' ').len();
                let tail = &out[..trimmed_len];
                if let Some(close_ch) = tail.chars().next_back()
                    && matches!(close_ch, ']' | '］' | '】')
                {
                    let without_close = &tail[..tail.len() - close_ch.len_utf8()];
                    if let Some((open_pos, open_len)) = find_unclosed_open_bracket(without_close) {
                        let clean_label = without_close[open_pos + open_len..].trim().to_owned();
                        if !clean_label.is_empty() {
                            out.truncate(open_pos);
                            out.push('[');
                            out.push_str(&clean_label);
                            out.push_str("](");
                            out.push_str(target);
                            out.push(')');
                            i = end;
                            continue;
                        }
                    }
                }
            }
            // Otherwise drop stray `LNK{idx}` so it never leaks into prose.
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

fn contains_markdown_link_or_code_tag(inner: &str) -> bool {
    inner.contains("](http")
        || inner.contains("](file:")
        || inner.contains("](command:")
        || inner.contains("](mailto:")
        || inner.contains("](./")
        || inner.contains("](../")
        || inner.contains("](#")
        || inner.contains("<code>")
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
        )
    })
}

/// Remove orphaned single backticks left by MT so a single dropped backtick never swallows
/// subsequent Markdown links (`[...](https://...)`) or HTML `<code>` tags into a giant broken
/// inline code span. Zero-allocation fast path when backticks are already balanced and valid.
fn sanitize_unbalanced_backticks(text: &str) -> Cow<'_, str> {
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
    if runs.is_empty() {
        return Cow::Borrowed(text);
    }

    // Fast path: check if every run pairs cleanly and no single-backtick span swallows links/HTML.
    let mut idx = 0;
    let mut balanced = true;
    while idx < runs.len() {
        let (open_pos, open_len) = runs[idx];
        let mut found = None;
        for (k, &(pos, len)) in runs.iter().enumerate().skip(idx + 1) {
            if len == open_len {
                found = Some((k, pos));
                break;
            }
        }
        let Some((close_k, close_pos)) = found else {
            balanced = false;
            break;
        };
        let inner = &text[open_pos + open_len..close_pos];
        if open_len == 1 && contains_markdown_link_or_code_tag(inner) {
            balanced = false;
            break;
        }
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
        let (open_pos, open_len) = runs[idx];
        let mut found = None;
        for (k, &(pos, len)) in runs.iter().enumerate().skip(idx + 1) {
            if len == open_len {
                found = Some((k, pos));
                break;
            }
        }
        let Some((close_k, close_pos)) = found else {
            // Unmatched run -> drop it.
            idx += 1;
            continue;
        };
        let inner = &text[open_pos + open_len..close_pos];
        let suspicious = open_len == 1
            && (contains_markdown_link_or_code_tag(inner)
                || (contains_cjk(inner) && !inner.is_empty()));
        if suspicious {
            // Treat `idx` as an orphaned backtick and try pairing from `idx + 1`.
            idx += 1;
            continue;
        }
        keep[idx] = true;
        keep[close_k] = true;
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

fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && trimmed[count * fence_char.len_utf8()..].trim().is_empty()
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

fn is_list_item(trimmed: &str) -> bool {
    trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || ordered_list_prefix_len(trimmed).is_some()
}

fn split_heading_prefix(trimmed: &str) -> Option<(&str, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') {
        return None;
    }
    let body = rest.trim_start_matches(' ');
    if body.is_empty() {
        return None;
    }
    let prefix_len = trimmed.len() - body.len();
    Some((&trimmed[..prefix_len], body))
}

fn split_list_or_quote_prefix(line: &str) -> Option<(&str, &str)> {
    let leading_ws = line.len() - line.trim_start_matches([' ', '\t']).len();
    let trimmed = &line[leading_ws..];
    if let Some(rest) = trimmed.strip_prefix("> ") {
        return Some((&line[..leading_ws + 2], rest.trim()));
    }
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return Some((&line[..leading_ws + 2], trimmed[2..].trim()));
    }
    if let Some(ordered_len) = ordered_list_prefix_len(trimmed) {
        let prefix_len = leading_ws + ordered_len;
        return Some((&line[..prefix_len], line[prefix_len..].trim()));
    }
    None
}

fn is_clangd_signature_heading(trimmed: &str) -> bool {
    const CLANGD_PREFIXES: [&str; 12] = [
        "function ",
        "instance-method ",
        "static-method ",
        "method ",
        "class ",
        "struct ",
        "enum ",
        "variable ",
        "field ",
        "macro ",
        "namespace ",
        "type-alias ",
    ];
    let Some(rest) = trimmed.strip_prefix("### ") else {
        return false;
    };
    CLANGD_PREFIXES.iter().any(|p| rest.starts_with(p))
}

fn extract_hover_markdown(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    match contents {
        Value::Object(map) => {
            let val = map.get("value").and_then(Value::as_str)?;
            Some(
                map.get("language")
                    .and_then(Value::as_str)
                    .map_or_else(|| val.to_owned(), |lang| format!("```{lang}\n{val}\n```")),
            )
        }
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                match item {
                    Value::String(s) => {
                        if !out.is_empty() {
                            out.push_str("\n\n");
                        }
                        out.push_str(s);
                    }
                    Value::Object(map) => {
                        if let Some(val) = map.get("value").and_then(Value::as_str) {
                            if !out.is_empty() {
                                out.push_str("\n\n");
                            }
                            if let Some(lang) = map.get("language").and_then(Value::as_str) {
                                out.push_str("```");
                                out.push_str(lang);
                                out.push('\n');
                                out.push_str(val);
                                out.push_str("\n```");
                            } else {
                                out.push_str(val);
                            }
                        }
                    }
                    _ => {}
                }
            }
            (!out.is_empty()).then_some(out)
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
            map.remove("language");
            map.insert("kind".to_owned(), Value::String("markdown".to_owned()));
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
