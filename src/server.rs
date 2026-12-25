//! Standalone LSP server (`rstrans-lsp`) implementing `hover`, `inlayHint`, and `codeLens`.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use dashmap::DashMap;
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    Cancel, DidChangeConfiguration, DidChangeTextDocument, DidCloseTextDocument,
    DidOpenTextDocument, Notification as _, ShowMessage,
};
use lsp_types::request::{
    CodeLensRefresh, CodeLensRequest, CodeLensResolve, ExecuteCommand, HoverRequest,
    InlayHintRefreshRequest, InlayHintRequest, Request as _, ShowMessageRequest,
};
use lsp_types::{
    CodeLensOptions, ExecuteCommandOptions, HoverProviderCapability, MessageActionItem,
    MessageType, OneOf, ServerCapabilities, ShowMessageParams, ShowMessageRequestParams,
    TextDocumentSyncCapability, TextDocumentSyncKind, WorkDoneProgressOptions,
};
use rstrans_cache::{CacheBackend, TranslationCache};
use rstrans_engine::TranslationEngine;
use rstrans_extract::MergeLineComments;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use crate::config::{
    ConfigPaths, ConfigSource, ZedConfig, default_cache_db_path, extract_workspace_root_from_json,
    load_config_from_paths, load_validated_config_or_default, resolve_for_lsp_update_with_paths,
};
use crate::doc::DocumentManager;
use crate::features::code_lens::{SHOW_TRANSLATION_COMMAND, handle_code_lens};
use crate::features::format_markdown_hard_breaks;
use crate::features::hover::handle_hover;
use crate::features::inlay_hint::handle_inlay_hint;
use crate::store::{CacheStoreAdapter, open_shared_cache};

/// LSP command ID to clear both in-memory LRU and SQLite translation caches.
pub const CLEAR_CACHE_COMMAND: &str = "rstrans.clearCache";
/// LSP command ID to display cache statistics and database path.
pub const CACHE_STATS_COMMAND: &str = "rstrans.cacheStats";
/// LSP command ID to reload configuration from disk (`.zed/rstrans.json` / `settings.json`).
pub const RELOAD_CONFIG_COMMAND: &str = "rstrans.reloadConfig";

#[expect(
    clippy::as_conversions,
    reason = "lsp_server::ErrorCode is a #[repr(i32)]-compatible enum with no From<ErrorCode> for i32"
)]
const fn error_code(code: lsp_server::ErrorCode) -> i32 {
    code as i32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobalSettingsPolicy {
    Include,
    Exclude,
}

/// Shared state for the standalone `rstrans-lsp` server.
pub struct ServerState {
    docs: DocumentManager,
    engine: TranslationEngine,
    cache: TranslationCache,
    cache_db_path: Option<PathBuf>,
    config: RwLock<Arc<ZedConfig>>,
    workspace_root: RwLock<Option<PathBuf>>,
    global_settings_policy: GlobalSettingsPolicy,
    in_flight: DashMap<RequestId, (u64, CancellationToken)>,
    next_in_flight_seq: AtomicU64,
    next_server_req_id: AtomicU64,
    inlay_hint_refresh_supported: AtomicBool,
    code_lens_refresh_supported: AtomicBool,
}

impl fmt::Debug for ServerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerState")
            .field("cache_db_path", &self.cache_db_path)
            .field("workspace_root", &self.workspace_root())
            .field("in_flight_len", &self.in_flight.len())
            .field(
                "inlay_hint_refresh_supported",
                &self.inlay_hint_refresh_supported.load(Ordering::Relaxed),
            )
            .field(
                "code_lens_refresh_supported",
                &self.code_lens_refresh_supported.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ServerState>();
};

fn read_lock<'a, T>(lock: &'a RwLock<T>, name: &str) -> std::sync::RwLockReadGuard<'a, T> {
    lock.read()
        .unwrap_or_else(|_| panic!("{name} lock poisoned"))
}

fn write_lock<'a, T>(lock: &'a RwLock<T>, name: &str) -> std::sync::RwLockWriteGuard<'a, T> {
    lock.write()
        .unwrap_or_else(|_| panic!("{name} lock poisoned"))
}

fn merge_line_comments_mode(config: &ZedConfig) -> MergeLineComments {
    if config.extract.merge_adjacent_line_comments {
        MergeLineComments::Enabled
    } else {
        MergeLineComments::Disabled
    }
}

impl ServerState {
    /// Construct server state with the given cache backend and initial [`ZedConfig`].
    ///
    /// Does not inherit the process working directory as `workspace_root`; pass an explicit root
    /// via [`Self::new_with_workspace`] when loading project-level `.zed/` files.
    ///
    /// # Errors
    /// Returns an error if `initial_config` fails validation, the translation cache cannot be
    /// opened, or the translation engine fails to initialize.
    pub fn new(cache_backend: CacheBackend, initial_config: ZedConfig) -> Result<Self> {
        Self::new_with_workspace(cache_backend, initial_config, None)
    }

    fn from_parts(
        cache: TranslationCache,
        cache_db_path: Option<PathBuf>,
        initial_config: ZedConfig,
        runtime_cfg: rstrans_protocol::config::RuntimeConfig,
        workspace_root: Option<PathBuf>,
        global_settings_policy: GlobalSettingsPolicy,
    ) -> Result<Self> {
        let store = Arc::new(CacheStoreAdapter::new(cache.clone()));
        let engine = TranslationEngine::new(runtime_cfg, store)
            .map_err(|err| anyhow::anyhow!("failed to initialize translation engine: {err}"))?;
        Ok(Self {
            docs: DocumentManager::new(),
            engine,
            cache,
            cache_db_path,
            config: RwLock::new(Arc::new(initial_config)),
            workspace_root: RwLock::new(workspace_root),
            global_settings_policy,
            in_flight: DashMap::new(),
            next_in_flight_seq: AtomicU64::new(1),
            next_server_req_id: AtomicU64::new(1),
            inlay_hint_refresh_supported: AtomicBool::new(true),
            code_lens_refresh_supported: AtomicBool::new(true),
        })
    }

    /// Construct server state with an explicit cache backend, initial config, and workspace root.
    ///
    /// # Errors
    /// Returns an error if `initial_config` fails validation, the translation cache cannot be
    /// opened, or the translation engine fails to initialize.
    pub fn new_with_workspace(
        cache_backend: CacheBackend,
        initial_config: ZedConfig,
        workspace_root: Option<PathBuf>,
    ) -> Result<Self> {
        let runtime_cfg = initial_config.to_runtime_config()?;
        let cache_db_path = match &cache_backend {
            CacheBackend::Persistent(path) => Some(path.clone()),
            CacheBackend::InMemory => None,
        };
        let cache = TranslationCache::open(cache_backend, runtime_cfg.cache.clone())
            .map_err(|err| anyhow::anyhow!("failed to open translation cache: {err}"))?;
        Self::from_parts(
            cache,
            cache_db_path,
            initial_config,
            runtime_cfg,
            workspace_root,
            GlobalSettingsPolicy::Exclude,
        )
    }

    fn from_shared_cache(
        cache: TranslationCache,
        cache_db_path: Option<PathBuf>,
        initial_config: ZedConfig,
        runtime_cfg: rstrans_protocol::config::RuntimeConfig,
        workspace_root: Option<PathBuf>,
    ) -> Result<Self> {
        Self::from_parts(
            cache,
            cache_db_path,
            initial_config,
            runtime_cfg,
            workspace_root,
            GlobalSettingsPolicy::Include,
        )
    }

    fn config_paths(&self, workspace_root: Option<&Path>) -> ConfigPaths {
        let mut paths = ConfigPaths::discover(workspace_root);
        if self.global_settings_policy == GlobalSettingsPolicy::Exclude {
            paths.global_zed_settings = None;
        }
        paths
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        read_lock(&self.workspace_root, "workspace_root").clone()
    }

    fn set_workspace_root(&self, root: Option<PathBuf>) {
        if let Some(path) = root {
            *write_lock(&self.workspace_root, "workspace_root") = Some(path);
        }
    }

    fn set_refresh_capabilities(&self, init_params: &Value) {
        let inlay_refresh = init_params
            .pointer("/capabilities/workspace/inlayHint/refreshSupport")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let lens_refresh = init_params
            .pointer("/capabilities/workspace/codeLens/refreshSupport")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.inlay_hint_refresh_supported
            .store(inlay_refresh, Ordering::Relaxed);
        self.code_lens_refresh_supported
            .store(lens_refresh, Ordering::Relaxed);
    }

    /// Cheap O(1) atomic-refcount snapshot of the active configuration (zero deep-clone).
    fn current_config(&self) -> Arc<ZedConfig> {
        Arc::clone(&read_lock(&self.config, "config"))
    }

    fn apply_config(&self, next: ZedConfig) -> Result<()> {
        let runtime_cfg = next.to_runtime_config()?;
        let next_cache_cfg = runtime_cfg.cache.clone();
        self.engine
            .update_config(runtime_cfg)
            .map_err(|err| anyhow::anyhow!("failed to hot-reload engine config: {err}"))?;
        self.cache.update_config_now(next_cache_cfg);
        let next_mode = merge_line_comments_mode(&next);
        let next_max_bytes = next.extract.max_file_size_bytes;
        let mut guard = write_lock(&self.config, "config");
        let prev_mode = merge_line_comments_mode(&guard);
        let prev_max_bytes = guard.extract.max_file_size_bytes;
        *guard = Arc::new(next);
        drop(guard);
        if next_max_bytes != prev_max_bytes {
            self.docs.reconcile_max_file_size(next_max_bytes, next_mode);
        }
        if next_mode != prev_mode {
            self.docs.reextract_all(next_mode);
        }
        Ok(())
    }

    fn next_request_id(&self) -> RequestId {
        let id = self.next_server_req_id.fetch_add(1, Ordering::Relaxed);
        RequestId::from(format!("rstrans-srv-{id}"))
    }
}

/// Build the advertised LSP [`ServerCapabilities`] for Zed.
fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(
            TextDocumentSyncKind::INCREMENTAL,
        )),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        code_lens_provider: Some(CodeLensOptions {
            resolve_provider: Some(true),
        }),
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: vec![
                SHOW_TRANSLATION_COMMAND.to_owned(),
                CLEAR_CACHE_COMMAND.to_owned(),
                CACHE_STATS_COMMAND.to_owned(),
                RELOAD_CONFIG_COMMAND.to_owned(),
            ],
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        ..ServerCapabilities::default()
    }
}

/// Run `rstrans-lsp` over process stdin/stdout.
///
/// # Errors
/// Returns an error if server initialization, tokio runtime creation, the LSP connection loop,
/// or stdio I/O thread shutdown fails.
pub fn run_stdio() -> Result<()> {
    let (connection, io_threads) = Connection::stdio();
    let (cfg, runtime_cfg, source) = load_validated_config_or_default();
    tracing::info!(?source, "loaded initial rstrans-lsp config");

    let db_path = default_cache_db_path();
    let opened = open_shared_cache(&db_path, runtime_cfg.cache.clone());
    let state = Arc::new(ServerState::from_shared_cache(
        opened.cache,
        opened.db_path,
        cfg,
        runtime_cfg,
        std::env::current_dir().ok(),
    )?);
    let rt = Runtime::new().context("failed to start tokio runtime")?;

    let loop_res = run_connection(&connection, &state, &rt);
    if let Err(err) = rt.block_on(state.cache.shutdown()) {
        tracing::warn!(error = %err, "failed to shut down translation cache cleanly");
    }
    // Drop our sender handle and bound spawned task shutdown before joining IO threads,
    // otherwise io_threads.join() deadlocks waiting for the sender channel to close.
    drop(connection);
    rt.shutdown_timeout(std::time::Duration::from_millis(200));
    loop_res?;
    io_threads.join().context("LSP IO threads failed")?;
    Ok(())
}

/// Run the LSP event loop against an arbitrary [`Connection`] (used by both stdio and tests).
///
/// # Errors
/// Returns an error if LSP capability serialization, handshake initialization, or shutdown fails.
pub fn run_connection(
    connection: &Connection,
    state: &Arc<ServerState>,
    rt: &Runtime,
) -> Result<()> {
    let caps = serde_json::to_value(server_capabilities())?;
    let mut init_params_val = connection.initialize(caps)?;
    let prev_ws = state.workspace_root();
    let ws_from_json = extract_workspace_root_from_json(&init_params_val);
    let ws_changed = ws_from_json.is_some() && ws_from_json != prev_ws;
    state.set_workspace_root(ws_from_json);
    state.set_refresh_capabilities(&init_params_val);

    let opts = init_params_val
        .get_mut("initializationOptions")
        .map_or(Value::Null, Value::take);
    let ws = state.workspace_root();
    let paths = state.config_paths(ws.as_deref());
    let reset_on_switch = ws_changed && prev_ws.is_some();
    match resolve_for_lsp_update_with_paths(&paths, opts) {
        Ok((resolved, source)) if source != ConfigSource::Default || reset_on_switch => {
            if let Err(err) = state.apply_config(resolved) {
                tracing::warn!(error = %err, "ignoring invalid initialize config");
                if reset_on_switch {
                    let _ = state.apply_config(ZedConfig::default());
                }
            } else {
                tracing::info!(%source, "resolved rstrans-lsp config on initialize");
            }
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(error = %err, "failed to resolve config on initialize");
            if reset_on_switch {
                let _ = state.apply_config(ZedConfig::default());
            }
        }
    }

    let loop_res: Result<()> = (|| {
        for msg in &connection.receiver {
            match msg {
                Message::Request(req) => {
                    if connection.handle_shutdown(&req)? {
                        break;
                    }
                    dispatch_request(req, state, connection, rt);
                }
                Message::Notification(notif) => {
                    if notif.method == lsp_types::notification::Exit::METHOD {
                        break;
                    }
                    handle_notification(notif, state, connection);
                }
                Message::Response(_resp) => {
                    // Server-initiated requests (e.g. showMessageRequest) require no further action.
                }
            }
        }
        Ok(())
    })();

    state.in_flight.retain(|_, (_, token)| {
        token.cancel();
        false
    });
    loop_res
}

fn workspace_refresh_messages(state: &ServerState) -> Vec<Message> {
    let mut msgs = Vec::with_capacity(2);
    if state.inlay_hint_refresh_supported.load(Ordering::Relaxed) {
        msgs.push(Message::Request(Request {
            id: state.next_request_id(),
            method: InlayHintRefreshRequest::METHOD.to_owned(),
            params: Value::Null,
        }));
    }
    if state.code_lens_refresh_supported.load(Ordering::Relaxed) {
        msgs.push(Message::Request(Request {
            id: state.next_request_id(),
            method: CodeLensRefresh::METHOD.to_owned(),
            params: Value::Null,
        }));
    }
    msgs
}

fn handle_notification(notif: Notification, state: &Arc<ServerState>, connection: &Connection) {
    match notif.method.as_str() {
        DidOpenTextDocument::METHOD => {
            match serde_json::from_value::<lsp_types::DidOpenTextDocumentParams>(notif.params) {
                Ok(params) => {
                    let cfg = state.current_config();
                    state.docs.open(
                        params.text_document.uri.to_string(),
                        params.text_document.version,
                        params.text_document.language_id,
                        params.text_document.text,
                        cfg.extract.max_file_size_bytes,
                        merge_line_comments_mode(&cfg),
                    );
                }
                Err(err) => tracing::warn!(error = %err, "malformed textDocument/didOpen params"),
            }
        }
        DidChangeTextDocument::METHOD => {
            match serde_json::from_value::<lsp_types::DidChangeTextDocumentParams>(notif.params) {
                Ok(params) => {
                    let cfg = state.current_config();
                    state.docs.apply_changes(
                        params.text_document.uri.as_str(),
                        params.text_document.version,
                        &params.content_changes,
                        cfg.extract.max_file_size_bytes,
                        merge_line_comments_mode(&cfg),
                    );
                }
                Err(err) => {
                    tracing::warn!(error = %err, "malformed textDocument/didChange params");
                }
            }
        }
        DidCloseTextDocument::METHOD => {
            match serde_json::from_value::<lsp_types::DidCloseTextDocumentParams>(notif.params) {
                Ok(params) => state.docs.close(params.text_document.uri.as_str()),
                Err(err) => {
                    tracing::warn!(error = %err, "malformed textDocument/didClose params");
                }
            }
        }
        DidChangeConfiguration::METHOD => {
            match serde_json::from_value::<lsp_types::DidChangeConfigurationParams>(notif.params) {
                Ok(params) => {
                    let ws = state.workspace_root();
                    let paths = state.config_paths(ws.as_deref());
                    match resolve_for_lsp_update_with_paths(&paths, params.settings) {
                        Ok((resolved, source)) => match state.apply_config(resolved) {
                            Ok(()) => {
                                tracing::info!(%source, "reloaded rstrans-lsp config");
                                for msg in workspace_refresh_messages(state) {
                                    let _ = connection.sender.send(msg);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "ignoring invalid didChangeConfiguration update");
                            }
                        },
                        Err(err) => {
                            tracing::warn!(error = %err, "ignoring malformed didChangeConfiguration update");
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "malformed workspace/didChangeConfiguration params");
                }
            }
        }
        Cancel::METHOD => match serde_json::from_value::<lsp_types::CancelParams>(notif.params) {
            Ok(params) => {
                let id = match params.id {
                    lsp_types::NumberOrString::Number(n) => RequestId::from(n),
                    lsp_types::NumberOrString::String(s) => RequestId::from(s),
                };
                if let Some((_, (_, token))) = state.in_flight.remove(&id) {
                    token.cancel();
                }
            }
            Err(err) => tracing::warn!(error = %err, "malformed $/cancelRequest params"),
        },
        _ => {}
    }
}

fn spawn_cancellable_request<P, R, F, Fut>(
    id: RequestId,
    method: &'static str,
    raw_params: Value,
    state: &Arc<ServerState>,
    connection: &Connection,
    rt: &Runtime,
    handler: F,
) where
    P: DeserializeOwned + Send + 'static,
    R: Serialize,
    F: FnOnce(P, Arc<ServerState>, Arc<ZedConfig>, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = R> + Send + 'static,
{
    let sender = connection.sender.clone();
    let params = match serde_json::from_value::<P>(raw_params) {
        Ok(params) => params,
        Err(err) => {
            tracing::warn!(method, error = %err, "invalid LSP request params");
            let _ = sender.send(Message::Response(Response::new_err(
                id,
                error_code(lsp_server::ErrorCode::InvalidParams),
                format!("invalid params for {method}: {err}"),
            )));
            return;
        }
    };
    let seq = state.next_in_flight_seq.fetch_add(1, Ordering::Relaxed);
    let cancel = CancellationToken::new();
    if let Some((_, prev_token)) = state.in_flight.insert(id.clone(), (seq, cancel.clone())) {
        prev_token.cancel();
    }
    let state = Arc::clone(state);
    rt.spawn(async move {
        let cfg = state.current_config();
        let res = handler(params, Arc::clone(&state), cfg, cancel.clone()).await;
        state.in_flight.remove_if(&id, |_, (s, _)| *s == seq);
        let resp = if cancel.is_cancelled() {
            Response::new_err(
                id,
                error_code(lsp_server::ErrorCode::RequestCanceled),
                "request cancelled".to_owned(),
            )
        } else {
            let val = serde_json::to_value(res).unwrap_or(Value::Null);
            Response::new_ok(id, val)
        };
        let _ = sender.send(Message::Response(resp));
    });
}

fn dispatch_request(req: Request, state: &Arc<ServerState>, connection: &Connection, rt: &Runtime) {
    let Request { id, method, params } = req;

    match method.as_str() {
        HoverRequest::METHOD => {
            spawn_cancellable_request::<lsp_types::HoverParams, _, _, _>(
                id,
                HoverRequest::METHOD,
                params,
                state,
                connection,
                rt,
                |p, st, cfg, cancel| async move {
                    handle_hover(&p, &st.docs, &st.engine, &cfg, cancel).await
                },
            );
        }
        InlayHintRequest::METHOD => {
            spawn_cancellable_request::<lsp_types::InlayHintParams, _, _, _>(
                id,
                InlayHintRequest::METHOD,
                params,
                state,
                connection,
                rt,
                |p, st, cfg, cancel| async move {
                    handle_inlay_hint(&p, &st.docs, &st.engine, &cfg, cancel).await
                },
            );
        }
        CodeLensRequest::METHOD => {
            spawn_cancellable_request::<lsp_types::CodeLensParams, _, _, _>(
                id,
                CodeLensRequest::METHOD,
                params,
                state,
                connection,
                rt,
                |p, st, cfg, cancel| async move {
                    handle_code_lens(&p, &st.docs, &st.engine, &cfg, cancel).await
                },
            );
        }
        CodeLensResolve::METHOD => {
            let resp = match serde_json::from_value::<lsp_types::CodeLens>(params) {
                Ok(lens) => Response::new_ok(id, serde_json::to_value(lens).unwrap_or(Value::Null)),
                Err(err) => {
                    tracing::warn!(method = CodeLensResolve::METHOD, error = %err, "invalid LSP request params");
                    Response::new_err(
                        id,
                        error_code(lsp_server::ErrorCode::InvalidParams),
                        format!("invalid params for {}: {err}", CodeLensResolve::METHOD),
                    )
                }
            };
            let _ = connection.sender.send(Message::Response(resp));
        }
        ExecuteCommand::METHOD => {
            handle_execute_command(params, id, state, connection, rt);
        }
        _ => {
            let _ = connection.sender.send(Message::Response(Response::new_err(
                id,
                error_code(lsp_server::ErrorCode::MethodNotFound),
                format!("method not found: {method}"),
            )));
        }
    }
}

fn show_message_notification(typ: MessageType, message: String) -> Option<Message> {
    let params = ShowMessageParams { typ, message };
    serde_json::to_value(params).ok().map(|val| {
        Message::Notification(Notification {
            method: ShowMessage::METHOD.to_owned(),
            params: val,
        })
    })
}

fn handle_execute_command(
    raw_params: Value,
    id: RequestId,
    state: &Arc<ServerState>,
    connection: &Connection,
    rt: &Runtime,
) {
    let params = match serde_json::from_value::<lsp_types::ExecuteCommandParams>(raw_params) {
        Ok(params) => params,
        Err(err) => {
            tracing::warn!(error = %err, "invalid workspace/executeCommand params");
            let _ = connection.sender.send(Message::Response(Response::new_err(
                id,
                error_code(lsp_server::ErrorCode::InvalidParams),
                format!("invalid params for workspace/executeCommand: {err}"),
            )));
            return;
        }
    };

    match params.command.as_str() {
        SHOW_TRANSLATION_COMMAND => exec_show_translation(&params.arguments, id, state, connection),
        CLEAR_CACHE_COMMAND => exec_clear_cache(id, state, connection, rt),
        CACHE_STATS_COMMAND => exec_cache_stats(id, state, connection, rt),
        RELOAD_CONFIG_COMMAND => exec_reload_config(id, state, connection),
        unknown => {
            tracing::warn!(command = unknown, "unknown executeCommand");
            let _ = connection.sender.send(Message::Response(Response::new_err(
                id,
                error_code(lsp_server::ErrorCode::InvalidParams),
                format!("unknown command: {unknown}"),
            )));
        }
    }
}

fn exec_show_translation(
    args: &[Value],
    id: RequestId,
    state: &Arc<ServerState>,
    connection: &Connection,
) {
    let original = args.first().and_then(Value::as_str).unwrap_or_default();
    let translated = args.get(1).and_then(Value::as_str).unwrap_or_default();
    if original.is_empty() && translated.is_empty() {
        tracing::warn!("rstrans.showTranslation called without non-empty string arguments");
        let _ = connection.sender.send(Message::Response(Response::new_err(
            id,
            error_code(lsp_server::ErrorCode::InvalidParams),
            "rstrans.showTranslation requires at least one non-empty string argument".to_owned(),
        )));
        return;
    }
    let card_msg = if original.is_empty() {
        format_markdown_hard_breaks(translated).into_owned()
    } else if translated.is_empty() {
        format_markdown_hard_breaks(original).into_owned()
    } else {
        format!(
            "---\n\n{}\n\n---\n\n{}",
            format_markdown_hard_breaks(translated),
            format_markdown_hard_breaks(original)
        )
    };
    let show_params = ShowMessageRequestParams {
        typ: MessageType::INFO,
        message: card_msg,
        actions: Some(vec![MessageActionItem {
            title: "Close".to_owned(),
            properties: std::collections::HashMap::default(),
        }]),
    };
    if let Ok(params_val) = serde_json::to_value(show_params) {
        let srv_req = Request {
            id: state.next_request_id(),
            method: ShowMessageRequest::METHOD.to_owned(),
            params: params_val,
        };
        let _ = connection.sender.send(Message::Request(srv_req));
    }
    let _ = connection
        .sender
        .send(Message::Response(Response::new_ok(id, Value::Null)));
}

fn exec_clear_cache(
    id: RequestId,
    state: &Arc<ServerState>,
    connection: &Connection,
    rt: &Runtime,
) {
    let sender = connection.sender.clone();
    let state = Arc::clone(state);
    rt.spawn(async move {
        let resp = match state.cache.clear().await {
            Ok(()) => {
                tracing::info!("cleared translation cache via rstrans.clearCache");
                for msg in workspace_refresh_messages(&state) {
                    let _ = sender.send(msg);
                }
                if let Some(msg) = show_message_notification(
                    MessageType::INFO,
                    "RsTrans: cleared translation cache (memory + SQLite).".to_owned(),
                ) {
                    let _ = sender.send(msg);
                }
                Response::new_ok(id, json!({ "cleared": true }))
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to clear translation cache");
                if let Some(msg) = show_message_notification(
                    MessageType::ERROR,
                    format!("RsTrans: failed to clear cache: {err}"),
                ) {
                    let _ = sender.send(msg);
                }
                Response::new_err(
                    id,
                    error_code(lsp_server::ErrorCode::InternalError),
                    err.to_string(),
                )
            }
        };
        let _ = sender.send(Message::Response(resp));
    });
}

fn exec_cache_stats(
    id: RequestId,
    state: &Arc<ServerState>,
    connection: &Connection,
    rt: &Runtime,
) {
    let sender = connection.sender.clone();
    let cache = state.cache.clone();
    let db_label = state
        .cache_db_path
        .as_ref()
        .map_or_else(|| "in-memory".to_owned(), |p| p.display().to_string());
    rt.spawn(async move {
        let resp = match cache.stats().await {
            Ok(report) => {
                let text = format!(
                    "RsTrans cache: memory={} disk={} hits={} misses={} db={db_label}",
                    report.memory_entries, report.disk_entries, report.hits, report.misses,
                );
                if let Some(msg) = show_message_notification(MessageType::INFO, text) {
                    let _ = sender.send(msg);
                }
                Response::new_ok(id, serde_json::to_value(report).unwrap_or(Value::Null))
            }
            Err(err) => {
                if let Some(msg) = show_message_notification(
                    MessageType::ERROR,
                    format!("RsTrans: failed to read cache stats: {err}"),
                ) {
                    let _ = sender.send(msg);
                }
                Response::new_err(
                    id,
                    error_code(lsp_server::ErrorCode::InternalError),
                    err.to_string(),
                )
            }
        };
        let _ = sender.send(Message::Response(resp));
    });
}

fn exec_reload_config(id: RequestId, state: &Arc<ServerState>, connection: &Connection) {
    let ws = state.workspace_root();
    let paths = state.config_paths(ws.as_deref());
    let resp = match load_config_from_paths(&paths)
        .and_then(|(resolved, source)| state.apply_config(resolved).map(|()| source))
    {
        Ok(source) => {
            for msg in workspace_refresh_messages(state) {
                let _ = connection.sender.send(msg);
            }
            if let Some(msg) = show_message_notification(
                MessageType::INFO,
                format!("RsTrans: reloaded config from {source}."),
            ) {
                let _ = connection.sender.send(msg);
            }
            Response::new_ok(id, json!({ "reloaded": true }))
        }
        Err(err) => {
            if let Some(msg) = show_message_notification(
                MessageType::ERROR,
                format!("RsTrans: failed to reload config: {err}"),
            ) {
                let _ = connection.sender.send(msg);
            }
            Response::new_err(
                id,
                error_code(lsp_server::ErrorCode::InternalError),
                err.to_string(),
            )
        }
    };
    let _ = connection.sender.send(Message::Response(resp));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertises_incremental_sync_hover_inlay_codelens_resolve_and_commands() {
        let caps = server_capabilities();
        assert_eq!(
            caps.text_document_sync,
            Some(TextDocumentSyncCapability::Kind(
                TextDocumentSyncKind::INCREMENTAL
            )),
            "must advertise incremental sync"
        );
        assert!(caps.hover_provider.is_some(), "must advertise hover");
        assert_eq!(
            caps.inlay_hint_provider,
            Some(OneOf::Left(true)),
            "must advertise inlay hints without resolveProvider"
        );
        assert_eq!(
            caps.code_lens_provider,
            Some(CodeLensOptions {
                resolve_provider: Some(true),
            }),
            "must advertise code lens with pass-through resolveProvider for Zed click activation"
        );
        let cmd = caps.execute_command_provider.expect("executeCommand");
        assert_eq!(
            cmd.commands,
            vec![
                SHOW_TRANSLATION_COMMAND.to_owned(),
                CLEAR_CACHE_COMMAND.to_owned(),
                CACHE_STATS_COMMAND.to_owned(),
                RELOAD_CONFIG_COMMAND.to_owned(),
            ],
            "must advertise expected commands"
        );
    }

    #[test]
    fn apply_config_reextracts_open_documents_and_updates_cache_config() {
        let mut cfg = ZedConfig::default();
        cfg.extract.merge_adjacent_line_comments = true;
        let state = ServerState::new(CacheBackend::InMemory, cfg.clone()).expect("server state");
        assert!(
            format!("{state:?}").contains("ServerState"),
            "Debug impl must format ServerState"
        );

        let uri = "file:///tmp/reextract_hot_reload.rs";
        let src = "// first comment line\n// second comment line\nfn main() {}\n";
        state.docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            src.to_owned(),
            1024 * 1024,
            MergeLineComments::Enabled,
        );
        assert_eq!(
            state.docs.snapshot(uri).expect("snapshot").comments().len(),
            1,
            "merged initially"
        );

        // Toggling merge_adjacent_line_comments to false must immediately re-extract open docs.
        cfg.extract.merge_adjacent_line_comments = false;
        cfg.cache.max_memory_entries = 128;
        state.apply_config(cfg.clone()).expect("apply disable");
        assert_eq!(
            state.docs.snapshot(uri).expect("snapshot").comments().len(),
            2,
            "splitting adjacent line comments should take effect immediately"
        );

        // Toggling back to true re-merges them.
        cfg.extract.merge_adjacent_line_comments = true;
        state.apply_config(cfg).expect("apply enable");
        assert_eq!(
            state.docs.snapshot(uri).expect("snapshot").comments().len(),
            1,
            "re-enabling merge should collapse adjacent line comments again"
        );
    }

    #[test]
    fn apply_config_reconciles_max_file_size_bytes_up_and_down() {
        let mut cfg = ZedConfig::default();
        cfg.extract.max_file_size_bytes = 1024;
        let state = ServerState::new(CacheBackend::InMemory, cfg.clone()).expect("server state");

        let uri = "file:///tmp/size_reconcile.rs";
        let src = format!("// {}\nfn main() {{}}\n", "x".repeat(1200));
        state.docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            src,
            cfg.extract.max_file_size_bytes,
            MergeLineComments::Enabled,
        );
        assert!(
            state.docs.snapshot(uri).is_none(),
            "doc exceeding initial max_file_size_bytes must not be indexed"
        );

        // Growing the limit indexes the previously skipped open document.
        cfg.extract.max_file_size_bytes = 4096;
        state.apply_config(cfg.clone()).expect("apply grow");
        assert!(
            state.docs.snapshot(uri).is_some(),
            "raising max_file_size_bytes must index previously skipped open doc"
        );

        // Shrinking the limit evicts the now-oversized document.
        cfg.extract.max_file_size_bytes = 1024;
        state.apply_config(cfg).expect("apply shrink");
        assert!(
            state.docs.snapshot(uri).is_none(),
            "lowering max_file_size_bytes must evict newly oversized open doc"
        );
    }

    #[test]
    fn workspace_refresh_messages_respect_client_capabilities() {
        let state = ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state");
        assert_eq!(
            workspace_refresh_messages(&state).len(),
            2,
            "default should emit both refresh requests"
        );

        let params = json!({
            "capabilities": {
                "workspace": {
                    "inlayHint": { "refreshSupport": false },
                    "codeLens": { "refreshSupport": true }
                }
            }
        });
        state.set_refresh_capabilities(&params);
        let msgs = workspace_refresh_messages(&state);
        assert_eq!(msgs.len(), 1, "only supported refresh request should emit");
        assert!(
            matches!(&msgs[0], Message::Request(r) if r.method == CodeLensRefresh::METHOD),
            "expected only codeLens/refresh"
        );
    }

    #[test]
    fn format_markdown_hard_breaks_borrows_single_line_and_normalizes_crlf() {
        assert!(matches!(
            format_markdown_hard_breaks("single line"),
            std::borrow::Cow::Borrowed("single line")
        ));
        assert_eq!(format_markdown_hard_breaks("a\nb\nc"), "a  \nb  \nc");
        assert_eq!(format_markdown_hard_breaks("a\r\nb\r\n"), "a  \nb\n");
    }

    #[test]
    fn initialize_resets_stale_workspace_config_when_switching_to_default_workspace() {
        let dir_a = tempfile::tempdir().expect("dir_a");
        let dir_b = tempfile::tempdir().expect("dir_b");
        let zed_a = dir_a.path().join(".zed");
        std::fs::create_dir_all(&zed_a).expect("mkdir .zed");
        std::fs::write(
            zed_a.join("rstrans.json"),
            r#"{ "browse": { "mode": "off" } }"#,
        )
        .expect("write dir_a config");

        let mut initial_cfg = ZedConfig::default();
        initial_cfg.browse.mode = crate::config::BrowseMode::Off;
        let state = Arc::new(
            ServerState::new_with_workspace(
                CacheBackend::InMemory,
                initial_cfg,
                Some(dir_a.path().to_path_buf()),
            )
            .expect("server state"),
        );

        let (server_conn, client_conn) = Connection::memory();
        let state_for_srv = Arc::clone(&state);
        let rt = Runtime::new().expect("tokio runtime");
        let srv_thread = std::thread::spawn(move || {
            run_connection(&server_conn, &state_for_srv, &rt).expect("run_connection");
        });

        let init_req = Request {
            id: RequestId::from(1),
            method: "initialize".to_owned(),
            params: json!({
                "capabilities": {},
                "workspaceFolders": [{ "uri": format!("file://{}", dir_b.path().display()), "name": "b" }]
            }),
        };
        client_conn
            .sender
            .send(Message::Request(init_req))
            .expect("send initialize");
        let _init_resp = client_conn.receiver.recv().expect("recv initialize resp");
        client_conn
            .sender
            .send(Message::Notification(Notification {
                method: "initialized".to_owned(),
                params: json!({}),
            }))
            .expect("send initialized");
        client_conn
            .sender
            .send(Message::Request(Request {
                id: RequestId::from(2),
                method: "shutdown".to_owned(),
                params: Value::Null,
            }))
            .expect("send shutdown");
        let _shutdown_resp = client_conn.receiver.recv().expect("recv shutdown resp");
        client_conn
            .sender
            .send(Message::Notification(Notification {
                method: "exit".to_owned(),
                params: Value::Null,
            }))
            .expect("send exit");
        srv_thread.join().expect("server thread join");

        assert_eq!(state.workspace_root().as_deref(), Some(dir_b.path()));
        assert_eq!(
            state.current_config().browse.mode,
            crate::config::BrowseMode::CodeLens,
            "switching from dir_a (Off) to unconfigured dir_b must reset to default CodeLens"
        );
    }

    #[test]
    fn initialize_resets_stale_config_on_invalid_new_workspace_and_exits_on_direct_exit() {
        let dir_a = tempfile::tempdir().expect("dir_a");
        let dir_b = tempfile::tempdir().expect("dir_b");
        let zed_b = dir_b.path().join(".zed");
        std::fs::create_dir_all(&zed_b).expect("mkdir .zed");
        std::fs::write(zed_b.join("rstrans.json"), "{ invalid json").expect("write invalid cfg");

        let mut initial_cfg = ZedConfig::default();
        initial_cfg.browse.mode = crate::config::BrowseMode::Off;
        let state = Arc::new(
            ServerState::new_with_workspace(
                CacheBackend::InMemory,
                initial_cfg,
                Some(dir_a.path().to_path_buf()),
            )
            .expect("server state"),
        );

        let (server_conn, client_conn) = Connection::memory();
        let state_for_srv = Arc::clone(&state);
        let rt = Runtime::new().expect("tokio runtime");
        let srv_thread = std::thread::spawn(move || {
            run_connection(&server_conn, &state_for_srv, &rt).expect("run_connection");
        });

        client_conn
            .sender
            .send(Message::Request(Request {
                id: RequestId::from(1),
                method: "initialize".to_owned(),
                params: json!({
                    "capabilities": {},
                    "workspaceFolders": [{ "uri": format!("file://{}", dir_b.path().display()), "name": "b" }]
                }),
            }))
            .expect("send initialize");
        let _ = client_conn.receiver.recv().expect("recv initialize resp");
        client_conn
            .sender
            .send(Message::Notification(Notification {
                method: "initialized".to_owned(),
                params: json!({}),
            }))
            .expect("send initialized");
        // Direct exit without preceding shutdown must still terminate run_connection cleanly.
        client_conn
            .sender
            .send(Message::Notification(Notification {
                method: "exit".to_owned(),
                params: Value::Null,
            }))
            .expect("send direct exit");
        srv_thread.join().expect("server thread join");

        assert_eq!(
            state.current_config().browse.mode,
            crate::config::BrowseMode::CodeLens,
            "invalid config in newly switched workspace must reset stale config to default"
        );
    }
}
