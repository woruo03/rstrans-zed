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
pub use crate::features::code_lens::SHOW_TRANSLATION_COMMAND;
use crate::features::code_lens::handle_code_lens;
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

fn err_response(id: RequestId, code: lsp_server::ErrorCode, msg: impl Into<String>) -> Response {
    Response::new_err(id, error_code(code), msg.into())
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
    shutting_down: AtomicBool,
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
            .field("shutting_down", &self.shutting_down.load(Ordering::Relaxed))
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
    /// Returns an error if `initial_config` fails validation or the translation cache cannot be
    /// opened.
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
    ) -> Self {
        let store = Arc::new(CacheStoreAdapter::new(cache.clone()));
        let engine = TranslationEngine::new(runtime_cfg, store);
        Self {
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
            shutting_down: AtomicBool::new(false),
        }
    }

    /// Construct server state with an explicit cache backend, initial config, and workspace root.
    ///
    /// # Errors
    /// Returns an error if `initial_config` fails validation or the translation cache cannot be
    /// opened.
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
        Ok(Self::from_parts(
            cache,
            cache_db_path,
            initial_config,
            runtime_cfg,
            workspace_root,
            GlobalSettingsPolicy::Exclude,
        ))
    }

    fn from_shared_cache(
        cache: TranslationCache,
        cache_db_path: Option<PathBuf>,
        initial_config: ZedConfig,
        runtime_cfg: rstrans_protocol::config::RuntimeConfig,
        workspace_root: Option<PathBuf>,
    ) -> Self {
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

    fn set_workspace_root(&self, root: PathBuf) {
        *write_lock(&self.workspace_root, "workspace_root") = Some(root);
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
        let _ = self.engine.update_config(runtime_cfg);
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
    ));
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
    let reset_on_switch = ws_changed && prev_ws.is_some();
    let paths = state.config_paths(ws_from_json.as_deref().or(prev_ws.as_deref()));
    if ws_changed && let Some(root) = ws_from_json {
        state.set_workspace_root(root);
    }
    state.set_refresh_capabilities(&init_params_val);

    let opts = init_params_val
        .get_mut("initializationOptions")
        .map_or(Value::Null, Value::take);
    match resolve_for_lsp_update_with_paths(&paths, opts).and_then(|(resolved, source)| {
        if source != ConfigSource::Default || reset_on_switch {
            state.apply_config(resolved)?;
            Ok(Some(source))
        } else {
            Ok(None)
        }
    }) {
        Ok(Some(source)) => tracing::info!(%source, "resolved rstrans-lsp config on initialize"),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(error = %err, "failed to apply initialize config");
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

    state.shutting_down.store(true, Ordering::Release);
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

fn parse_request_params<P: DeserializeOwned>(
    id: &RequestId,
    method: &'static str,
    raw: Value,
    connection: &Connection,
) -> Option<P> {
    match serde_json::from_value(raw) {
        Ok(params) => Some(params),
        Err(err) => {
            tracing::warn!(method, error = %err, "invalid LSP request params");
            let _ = connection.sender.send(Message::Response(err_response(
                id.clone(),
                lsp_server::ErrorCode::InvalidParams,
                format!("invalid params for {method}: {err}"),
            )));
            None
        }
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
    let Some(params) = parse_request_params::<P>(&id, method, raw_params, connection) else {
        return;
    };
    let sender = connection.sender.clone();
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
        if state.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let resp = if cancel.is_cancelled() {
            err_response(
                id,
                lsp_server::ErrorCode::RequestCanceled,
                "request cancelled",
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
            if let Some(lens) = parse_request_params::<lsp_types::CodeLens>(
                &id,
                CodeLensResolve::METHOD,
                params,
                connection,
            ) {
                let resp = Response::new_ok(id, serde_json::to_value(lens).unwrap_or(Value::Null));
                let _ = connection.sender.send(Message::Response(resp));
            }
        }
        ExecuteCommand::METHOD => {
            handle_execute_command(params, id, state, connection, rt);
        }
        _ => {
            let _ = connection.sender.send(Message::Response(err_response(
                id,
                lsp_server::ErrorCode::MethodNotFound,
                format!("method not found: {method}"),
            )));
        }
    }
}

fn send_show_message<E>(
    send: impl FnOnce(Message) -> std::result::Result<(), E>,
    typ: MessageType,
    message: impl Into<String>,
) {
    let params = ShowMessageParams {
        typ,
        message: message.into(),
    };
    if let Ok(val) = serde_json::to_value(params) {
        let _ = send(Message::Notification(Notification {
            method: ShowMessage::METHOD.to_owned(),
            params: val,
        }));
    }
}

fn handle_execute_command(
    raw_params: Value,
    id: RequestId,
    state: &Arc<ServerState>,
    connection: &Connection,
    rt: &Runtime,
) {
    let Some(params) = parse_request_params::<lsp_types::ExecuteCommandParams>(
        &id,
        ExecuteCommand::METHOD,
        raw_params,
        connection,
    ) else {
        return;
    };

    match params.command.as_str() {
        SHOW_TRANSLATION_COMMAND => exec_show_translation(&params.arguments, id, state, connection),
        CLEAR_CACHE_COMMAND => exec_clear_cache(id, state, connection, rt),
        CACHE_STATS_COMMAND => exec_cache_stats(id, state, connection, rt),
        RELOAD_CONFIG_COMMAND => exec_reload_config(id, state, connection),
        unknown => {
            tracing::warn!(command = unknown, "unknown executeCommand");
            let _ = connection.sender.send(Message::Response(err_response(
                id,
                lsp_server::ErrorCode::InvalidParams,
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
        let _ = connection.sender.send(Message::Response(err_response(
            id,
            lsp_server::ErrorCode::InvalidParams,
            "rstrans.showTranslation requires at least one non-empty string argument",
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
        let result = state.cache.clear().await;
        if state.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let resp = match result {
            Ok(()) => {
                tracing::info!("cleared translation cache via rstrans.clearCache");
                for msg in workspace_refresh_messages(&state) {
                    let _ = sender.send(msg);
                }
                send_show_message(
                    |msg| sender.send(msg),
                    MessageType::INFO,
                    "RsTrans: cleared translation cache (memory + SQLite).",
                );
                Response::new_ok(id, json!({ "cleared": true }))
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to clear translation cache");
                send_show_message(
                    |msg| sender.send(msg),
                    MessageType::ERROR,
                    format!("RsTrans: failed to clear cache: {err}"),
                );
                err_response(id, lsp_server::ErrorCode::InternalError, err.to_string())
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
    let state = Arc::clone(state);
    let db_label = state
        .cache_db_path
        .as_ref()
        .map_or_else(|| "in-memory".to_owned(), |p| p.display().to_string());
    rt.spawn(async move {
        let result = state.cache.stats().await;
        if state.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let resp = match result {
            Ok(report) => {
                let text = format!(
                    "RsTrans cache: memory={} disk={} hits={} misses={} db={db_label}",
                    report.memory_entries, report.disk_entries, report.hits, report.misses,
                );
                send_show_message(|msg| sender.send(msg), MessageType::INFO, text);
                Response::new_ok(id, serde_json::to_value(report).unwrap_or(Value::Null))
            }
            Err(err) => {
                send_show_message(
                    |msg| sender.send(msg),
                    MessageType::ERROR,
                    format!("RsTrans: failed to read cache stats: {err}"),
                );
                err_response(id, lsp_server::ErrorCode::InternalError, err.to_string())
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
            send_show_message(
                |msg| connection.sender.send(msg),
                MessageType::INFO,
                format!("RsTrans: reloaded config from {source}."),
            );
            Response::new_ok(id, json!({ "reloaded": true }))
        }
        Err(err) => {
            send_show_message(
                |msg| connection.sender.send(msg),
                MessageType::ERROR,
                format!("RsTrans: failed to reload config: {err}"),
            );
            err_response(id, lsp_server::ErrorCode::InternalError, err.to_string())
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

    struct MemServerHarness {
        conn: Connection,
        handle: Option<std::thread::JoinHandle<()>>,
        next_id: i32,
    }

    impl MemServerHarness {
        fn start(state: Arc<ServerState>) -> Self {
            let (client_conn, server_conn) = Connection::memory();
            let handle = std::thread::spawn(move || {
                let rt = Runtime::new().expect("tokio runtime");
                run_connection(&server_conn, &state, &rt).expect("run_connection");
            });
            Self {
                conn: client_conn,
                handle: Some(handle),
                next_id: 1,
            }
        }

        fn send_req(&mut self, method: &str, params: Value) -> RequestId {
            let id = RequestId::from(self.next_id);
            self.next_id += 1;
            self.send_req_with_id(id.clone(), method, params);
            id
        }

        fn send_req_with_id(&self, id: RequestId, method: &str, params: Value) {
            self.conn
                .sender
                .send(Message::Request(Request {
                    id,
                    method: method.to_owned(),
                    params,
                }))
                .expect("send request");
        }

        fn req(&mut self, method: &str, params: Value) -> Response {
            let id = self.send_req(method, params);
            match self.recv() {
                Message::Response(resp) => {
                    assert_eq!(resp.id, id, "response id must match request for {method}");
                    resp
                }
                other => panic!("expected response for {method}, got {other:?}"),
            }
        }

        fn initialize(&mut self, params: Value) -> Response {
            let resp = self.req("initialize", params);
            self.notify("initialized", json!({}));
            resp
        }

        fn notify(&self, method: &str, params: Value) {
            self.conn
                .sender
                .send(Message::Notification(Notification {
                    method: method.to_owned(),
                    params,
                }))
                .expect("send notification");
        }

        fn recv(&self) -> Message {
            self.conn
                .receiver
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("recv LSP message")
        }

        fn assert_no_pending_message(&self) {
            assert!(
                self.conn
                    .receiver
                    .recv_timeout(std::time::Duration::from_millis(80))
                    .is_err(),
                "expected no unexpected server message"
            );
        }

        fn shutdown(mut self) {
            let _ = self.req("shutdown", Value::Null);
            self.notify("exit", Value::Null);
            if let Some(handle) = self.handle.take() {
                handle.join().expect("server thread joined");
            }
        }
    }

    #[test]
    fn global_settings_policy_exclude_vs_include() {
        let ws = Path::new("/tmp/test-ws");
        let isolated =
            ServerState::new_with_workspace(CacheBackend::InMemory, ZedConfig::default(), None)
                .expect("isolated state");
        assert_eq!(
            isolated.config_paths(Some(ws)).global_zed_settings,
            None,
            "new_with_workspace must exclude host global Zed settings"
        );

        let cfg = ZedConfig::default();
        let rt_cfg = cfg.to_runtime_config().expect("runtime cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let shared = ServerState::from_shared_cache(cache, None, cfg, rt_cfg, None);
        assert_eq!(
            shared.config_paths(Some(ws)).global_zed_settings,
            ConfigPaths::discover(Some(ws)).global_zed_settings,
            "from_shared_cache must include global Zed settings discovery"
        );
    }

    #[test]
    fn server_state_rejects_invalid_initial_config_and_apply_config_is_atomic() {
        let mut invalid = ZedConfig::default();
        invalid.extract.max_file_size_bytes = 512;
        assert!(
            ServerState::new(CacheBackend::InMemory, invalid.clone()).is_err(),
            "invalid initial config must be rejected"
        );

        let mut initial = ZedConfig::default();
        initial.browse.mode = crate::config::BrowseMode::InlayHint;
        let state = ServerState::new(CacheBackend::InMemory, initial).expect("valid state");
        let uri = "file:///tmp/atomic.rs";
        state.docs.open(
            uri.to_owned(),
            1,
            "rust".to_owned(),
            "// Keep me\n".to_owned(),
            1024 * 1024,
            MergeLineComments::Enabled,
        );

        assert!(
            state.apply_config(invalid).is_err(),
            "invalid apply_config must return Err"
        );
        assert_eq!(
            state.current_config().browse.mode,
            crate::config::BrowseMode::InlayHint,
            "failed apply_config must leave active config untouched"
        );
        assert!(
            state.docs.snapshot(uri).is_some(),
            "failed apply_config must leave open documents intact"
        );
    }

    #[test]
    fn workspace_refresh_messages_cover_all_capability_combinations() {
        let state = ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state");

        state.set_refresh_capabilities(&json!({
            "capabilities": {
                "workspace": {
                    "inlayHint": { "refreshSupport": false },
                    "codeLens": { "refreshSupport": false }
                }
            }
        }));
        assert_eq!(
            workspace_refresh_messages(&state).len(),
            0,
            "disabling both refresh capabilities must suppress all refresh requests"
        );

        state.set_refresh_capabilities(&json!({
            "capabilities": {
                "workspace": {
                    "inlayHint": { "refreshSupport": true },
                    "codeLens": { "refreshSupport": false }
                }
            }
        }));
        let inlay_only = workspace_refresh_messages(&state);
        assert_eq!(inlay_only.len(), 1);
        assert!(matches!(
            &inlay_only[0],
            Message::Request(r) if r.method == InlayHintRefreshRequest::METHOD
        ));

        state.set_refresh_capabilities(&json!({}));
        assert_eq!(
            workspace_refresh_messages(&state).len(),
            2,
            "omitted refreshSupport flags must default to true"
        );

        let id1 = state.next_request_id();
        let id2 = state.next_request_id();
        assert_ne!(id1, id2, "server request IDs must be strictly distinct");
    }

    #[test]
    fn initialize_resolves_root_uri_init_options_and_ignores_invalid_init_options() {
        // 1. rootUri resolves workspace and loads .zed/rstrans.json.
        let dir = tempfile::tempdir().expect("tempdir");
        let zed_dir = dir.path().join(".zed");
        std::fs::create_dir_all(&zed_dir).expect("mkdir .zed");
        std::fs::write(
            zed_dir.join("rstrans.json"),
            r#"{ "browse": { "mode": "inlayHint" }, "languages": { "target": "ja" } }"#,
        )
        .expect("write standalone");

        let state = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        let resp = harness.initialize(json!({
            "capabilities": {},
            "rootUri": format!("file://{}", dir.path().display())
        }));
        assert!(resp.error.is_none());
        harness.shutdown();
        assert_eq!(state.workspace_root().as_deref(), Some(dir.path()));
        assert_eq!(
            state.current_config().browse.mode,
            crate::config::BrowseMode::InlayHint
        );
        assert_eq!(state.current_config().languages.target, "ja");

        // 2. Valid initializationOptions applies when no standalone file exists;
        //    invalid initializationOptions preserves initial config.
        let state2 = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state2"),
        );
        let mut h2 = MemServerHarness::start(Arc::clone(&state2));
        h2.initialize(json!({
            "capabilities": {},
            "initializationOptions": { "hover": { "enabled": true }, "browse": { "mode": "both" } }
        }));
        h2.shutdown();
        assert!(state2.current_config().hover.enabled);
        assert_eq!(
            state2.current_config().browse.mode,
            crate::config::BrowseMode::Both
        );

        let state3 = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state3"),
        );
        let mut h3 = MemServerHarness::start(Arc::clone(&state3));
        h3.initialize(json!({
            "capabilities": {},
            "initializationOptions": { "network": { "timeoutMs": 0 } }
        }));
        h3.shutdown();
        assert_eq!(
            state3.current_config().network.timeout_ms,
            ZedConfig::default().network.timeout_ms,
            "invalid initializationOptions must be ignored"
        );
    }

    #[test]
    fn malformed_notifications_and_client_responses_do_not_disrupt_session() {
        let mut cfg = ZedConfig::default();
        cfg.browse.mode = crate::config::BrowseMode::Off;
        let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("state"));
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({ "capabilities": {} }));

        for method in [
            DidOpenTextDocument::METHOD,
            DidChangeTextDocument::METHOD,
            DidCloseTextDocument::METHOD,
            DidChangeConfiguration::METHOD,
            Cancel::METHOD,
            "rstrans/unhandledNotification",
        ] {
            harness.notify(method, json!({ "malformed": true }));
        }
        // Client responses to server-initiated requests are safely ignored.
        harness
            .conn
            .sender
            .send(Message::Response(Response::new_ok(
                RequestId::from("srv-1".to_owned()),
                Value::Null,
            )))
            .expect("send response");

        // Session remains fully operational: open, edit, close work cleanly.
        let uri = "file:///tmp/survives.rs";
        harness.notify(
            DidOpenTextDocument::METHOD,
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": "// Alive comment\n"
                }
            }),
        );
        harness.notify(
            DidChangeTextDocument::METHOD,
            json!({
                "textDocument": { "uri": uri, "version": 2 },
                "contentChanges": [{ "text": "// Updated comment\n" }]
            }),
        );
        let lens_resp = harness.req(
            CodeLensRequest::METHOD,
            json!({ "textDocument": { "uri": uri } }),
        );
        assert!(lens_resp.error.is_none());
        assert_eq!(
            state.docs.snapshot(uri).expect("doc synced").comments()[0].clean_text,
            "Updated comment"
        );

        harness.notify(
            DidCloseTextDocument::METHOD,
            json!({ "textDocument": { "uri": uri } }),
        );
        let _ = harness.req(
            CodeLensRequest::METHOD,
            json!({ "textDocument": { "uri": uri } }),
        );
        assert!(
            state.docs.snapshot(uri).is_none(),
            "didClose must evict document"
        );
        harness.shutdown();
    }

    #[test]
    fn did_change_configuration_invalid_keeps_state_and_valid_reloads_and_reextracts() {
        let state = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({ "capabilities": {} }));

        let uri = "file:///tmp/hot_cfg.rs";
        harness.notify(
            DidOpenTextDocument::METHOD,
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": format!("// Line 1\n// Line 2\n// {}\n", "x".repeat(1200))
                }
            }),
        );

        // Schema-invalid and semantically-invalid updates are ignored with no refreshes.
        harness.notify(
            DidChangeConfiguration::METHOD,
            json!({ "settings": { "browse": { "mode": "noSuchMode" } } }),
        );
        harness.notify(
            DidChangeConfiguration::METHOD,
            json!({ "settings": { "extract": { "maxFileSizeBytes": 512 } } }),
        );
        harness.assert_no_pending_message();
        assert_eq!(
            state.current_config().extract.max_file_size_bytes,
            ZedConfig::default().extract.max_file_size_bytes
        );

        // Valid update shrinks maxFileSizeBytes -> evicts >1024B doc and emits 2 refreshes.
        harness.notify(
            DidChangeConfiguration::METHOD,
            json!({
                "settings": {
                    "extract": { "maxFileSizeBytes": 1024, "mergeAdjacentLineComments": false }
                }
            }),
        );
        let _ = harness.recv();
        let _ = harness.recv();
        assert!(
            state.docs.snapshot(uri).is_none(),
            "shrinking maxFileSizeBytes via didChangeConfiguration must evict oversized doc"
        );

        // Raising maxFileSizeBytes re-indexes doc with mergeAdjacentLineComments=false (3 blocks).
        harness.notify(
            DidChangeConfiguration::METHOD,
            json!({
                "settings": {
                    "extract": { "maxFileSizeBytes": 4096, "mergeAdjacentLineComments": false }
                }
            }),
        );
        let _ = harness.recv();
        let _ = harness.recv();
        assert_eq!(
            state
                .docs
                .snapshot(uri)
                .expect("reindexed")
                .comments()
                .len(),
            3,
            "re-indexed doc must reflect mergeAdjacentLineComments=false"
        );
        harness.shutdown();
    }

    #[test]
    fn execute_command_show_translation_formats_all_argument_variants() {
        let state = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({ "capabilities": {} }));

        // Both original and translated -> divider card with translated first.
        let id1 = harness.send_req(
            ExecuteCommand::METHOD,
            json!({
                "command": SHOW_TRANSLATION_COMMAND,
                "arguments": ["Line 1\nLine 2", "译文1\n译文2"]
            }),
        );
        match harness.recv() {
            Message::Request(r) => {
                assert_eq!(r.method, ShowMessageRequest::METHOD);
                let msg = r.params["message"].as_str().expect("card message");
                assert_eq!(msg, "---\n\n译文1  \n译文2\n\n---\n\nLine 1  \nLine 2");
                assert_eq!(r.params["actions"][0]["title"], "Close");
            }
            other => panic!("expected showMessageRequest, got {other:?}"),
        }
        assert!(matches!(harness.recv(), Message::Response(r) if r.id == id1 && r.error.is_none()));

        // Only original non-empty.
        let id2 = harness.send_req(
            ExecuteCommand::METHOD,
            json!({ "command": SHOW_TRANSLATION_COMMAND, "arguments": ["Only orig", ""] }),
        );
        match harness.recv() {
            Message::Request(r) => {
                assert_eq!(r.params["message"].as_str(), Some("Only orig"));
            }
            other => panic!("expected showMessageRequest, got {other:?}"),
        }
        assert!(matches!(harness.recv(), Message::Response(r) if r.id == id2 && r.error.is_none()));

        // Only translated non-empty.
        let id3 = harness.send_req(
            ExecuteCommand::METHOD,
            json!({ "command": SHOW_TRANSLATION_COMMAND, "arguments": ["", "仅译文"] }),
        );
        match harness.recv() {
            Message::Request(r) => {
                assert_eq!(r.params["message"].as_str(), Some("仅译文"));
            }
            other => panic!("expected showMessageRequest, got {other:?}"),
        }
        assert!(matches!(harness.recv(), Message::Response(r) if r.id == id3 && r.error.is_none()));

        // Both empty or non-string -> InvalidParams (-32602).
        for bad_args in [json!(["", ""]), json!([123, 456])] {
            let err_resp = harness.req(
                ExecuteCommand::METHOD,
                json!({ "command": SHOW_TRANSLATION_COMMAND, "arguments": bad_args }),
            );
            assert_eq!(
                err_resp.error.expect("must fail").code,
                error_code(lsp_server::ErrorCode::InvalidParams)
            );
        }
        harness.shutdown();
    }

    #[test]
    fn execute_command_reload_config_handles_success_and_corrupt_disk_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zed_dir = dir.path().join(".zed");
        std::fs::create_dir_all(&zed_dir).expect("mkdir .zed");
        let cfg_file = zed_dir.join("rstrans.json");
        std::fs::write(&cfg_file, r#"{ "languages": { "target": "ja" } }"#).expect("write v1");

        let state = Arc::new(
            ServerState::new_with_workspace(
                CacheBackend::InMemory,
                ZedConfig::default(),
                Some(dir.path().to_path_buf()),
            )
            .expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({
            "capabilities": {
                "workspace": {
                    "inlayHint": { "refreshSupport": false },
                    "codeLens": { "refreshSupport": true }
                }
            }
        }));

        // Update file on disk and trigger reloadConfig.
        std::fs::write(&cfg_file, r#"{ "languages": { "target": "de" } }"#).expect("write v2");
        let req_id = harness.send_req(
            ExecuteCommand::METHOD,
            json!({ "command": RELOAD_CONFIG_COMMAND, "arguments": [] }),
        );
        // Expect 1 refresh (codeLens only) + 1 INFO showMessage + 1 ok response.
        let mut saw_refresh = false;
        let mut saw_info = false;
        let mut saw_ok = false;
        for _ in 0..3 {
            match harness.recv() {
                Message::Request(r) if r.method == CodeLensRefresh::METHOD => saw_refresh = true,
                Message::Notification(n) if n.method == ShowMessage::METHOD => {
                    assert_eq!(n.params["type"], 3, "INFO message type is 3");
                    saw_info = true;
                }
                Message::Response(r) if r.id == req_id => {
                    assert_eq!(r.result, Some(json!({ "reloaded": true })));
                    saw_ok = true;
                }
                other => panic!("unexpected reload msg: {other:?}"),
            }
        }
        assert!(saw_refresh && saw_info && saw_ok);
        assert_eq!(state.current_config().languages.target, "de");

        // Corrupt file on disk -> ERROR notification + InternalError response; config stays "de".
        std::fs::write(&cfg_file, "{ broken").expect("write broken");
        let err_id = harness.send_req(
            ExecuteCommand::METHOD,
            json!({ "command": RELOAD_CONFIG_COMMAND, "arguments": [] }),
        );
        let err_notif = harness.recv();
        assert!(
            matches!(err_notif, Message::Notification(ref n) if n.method == ShowMessage::METHOD && n.params["type"] == 1),
            "corrupt reload must emit ERROR showMessage, got {err_notif:?}"
        );
        let err_resp = harness.recv();
        assert!(
            matches!(
                err_resp,
                Message::Response(ref r)
                    if r.id == err_id
                        && r.error.as_ref().map(|e| e.code)
                            == Some(error_code(lsp_server::ErrorCode::InternalError))
            ),
            "corrupt reload must return InternalError, got {err_resp:?}"
        );
        assert_eq!(state.current_config().languages.target, "de");
        harness.shutdown();
    }

    #[test]
    fn execute_command_cache_stats_in_memory_and_clear_cache_respect_refresh_caps() {
        let state = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({
            "capabilities": {
                "workspace": {
                    "inlayHint": { "refreshSupport": false },
                    "codeLens": { "refreshSupport": false }
                }
            }
        }));

        let stats_id = harness.send_req(
            ExecuteCommand::METHOD,
            json!({ "command": CACHE_STATS_COMMAND, "arguments": [] }),
        );
        let mut saw_in_memory = false;
        let mut saw_stats_resp = false;
        for _ in 0..2 {
            match harness.recv() {
                Message::Notification(n) if n.method == ShowMessage::METHOD => {
                    let msg = n.params["message"].as_str().expect("stats msg");
                    assert!(
                        msg.contains("db=in-memory"),
                        "in-memory cacheStats must report db=in-memory, got: {msg}"
                    );
                    saw_in_memory = true;
                }
                Message::Response(r) if r.id == stats_id => {
                    assert!(r.error.is_none());
                    assert!(r.result.expect("stats payload").is_object());
                    saw_stats_resp = true;
                }
                other => panic!("unexpected stats msg: {other:?}"),
            }
        }
        assert!(saw_in_memory && saw_stats_resp);

        // With both refresh capabilities disabled, clearCache sends only showMessage + response.
        let clear_id = harness.send_req(
            ExecuteCommand::METHOD,
            json!({ "command": CLEAR_CACHE_COMMAND, "arguments": [] }),
        );
        let mut saw_clear_notif = false;
        let mut saw_clear_resp = false;
        for _ in 0..2 {
            match harness.recv() {
                Message::Notification(n) if n.method == ShowMessage::METHOD => {
                    saw_clear_notif = true;
                }
                Message::Response(r) if r.id == clear_id => {
                    assert_eq!(r.result, Some(json!({ "cleared": true })));
                    saw_clear_resp = true;
                }
                other => panic!("unexpected clearCache msg: {other:?}"),
            }
        }
        assert!(saw_clear_notif && saw_clear_resp);
        harness.assert_no_pending_message();
        harness.shutdown();
    }

    #[test]
    fn dispatch_request_rejects_invalid_params_for_every_method_and_unknown_method() {
        let state = Arc::new(
            ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({ "capabilities": {} }));

        for method in [
            HoverRequest::METHOD,
            InlayHintRequest::METHOD,
            CodeLensRequest::METHOD,
            CodeLensResolve::METHOD,
            ExecuteCommand::METHOD,
        ] {
            let resp = harness.req(method, json!({ "invalid": 123 }));
            assert_eq!(
                resp.error.expect("invalid params must fail").code,
                error_code(lsp_server::ErrorCode::InvalidParams),
                "method {method} must return InvalidParams (-32602)"
            );
        }

        let unknown_cmd = harness.req(
            ExecuteCommand::METHOD,
            json!({ "command": "rstrans.nope", "arguments": [] }),
        );
        assert_eq!(
            unknown_cmd.error.expect("unknown command").code,
            error_code(lsp_server::ErrorCode::InvalidParams)
        );

        let unknown_method = harness.req("rstrans/noSuchMethod", json!({}));
        assert_eq!(
            unknown_method.error.expect("unknown method").code,
            error_code(lsp_server::ErrorCode::MethodNotFound)
        );
        harness.shutdown();
    }

    #[test]
    fn cancel_request_supports_string_and_numeric_ids_and_unknown_id_noop() {
        let rt = Runtime::new().expect("tokio runtime");
        let mock = rt.block_on(async {
            let srv = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/v1/chat/completions"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(400))
                        .set_body_json(json!({
                            "choices": [{ "message": { "content": "延迟译文" } }]
                        })),
                )
                .mount(&srv)
                .await;
            srv
        });

        let cfg = crate::test_support::mock_openai_config(format!("{}/v1", mock.uri()));
        let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("state"));
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({ "capabilities": {} }));

        let uri = "file:///tmp/cancel_unit.rs";
        harness.notify(
            DidOpenTextDocument::METHOD,
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": "// Slow unit cancel comment\n"
                }
            }),
        );

        // Canceling an unknown ID is a harmless no-op.
        harness.notify(Cancel::METHOD, json!({ "id": "nonexistent-id" }));

        // Cancel a request identified by a string RequestId.
        let str_id = RequestId::from("req-str-cancel".to_owned());
        harness.send_req_with_id(
            str_id.clone(),
            HoverRequest::METHOD,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": 0, "character": 5 }
            }),
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
        harness.notify(Cancel::METHOD, json!({ "id": "req-str-cancel" }));
        match harness.recv() {
            Message::Response(r) => {
                assert_eq!(r.id, str_id);
                assert_eq!(
                    r.error.expect("canceled").code,
                    error_code(lsp_server::ErrorCode::RequestCanceled)
                );
            }
            other => panic!("expected RequestCanceled response, got {other:?}"),
        }

        // Cancel a request identified by a numeric RequestId.
        let num_id = RequestId::from(77);
        harness.send_req_with_id(
            num_id.clone(),
            CodeLensRequest::METHOD,
            json!({ "textDocument": { "uri": uri } }),
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
        harness.notify(Cancel::METHOD, json!({ "id": 77 }));
        match harness.recv() {
            Message::Response(r) => {
                assert_eq!(r.id, num_id);
                assert_eq!(
                    r.error.expect("canceled").code,
                    error_code(lsp_server::ErrorCode::RequestCanceled)
                );
            }
            other => panic!("expected RequestCanceled response, got {other:?}"),
        }
        harness.shutdown();
    }

    #[test]
    fn initialize_switch_to_semantically_invalid_workspace_resets_to_default_and_valid_applies() {
        let dir_a = tempfile::tempdir().expect("dir_a");
        let dir_b = tempfile::tempdir().expect("dir_b");
        let zed_b = dir_b.path().join(".zed");
        std::fs::create_dir_all(&zed_b).expect("mkdir .zed");
        // Valid JSONC, semantically invalid (timeoutMs == 0) -> triggers apply_config Err path.
        std::fs::write(
            zed_b.join("rstrans.json"),
            r#"{ "network": { "timeoutMs": 0 } }"#,
        )
        .expect("write semantic invalid");

        let mut initial_cfg = ZedConfig::default();
        initial_cfg.browse.mode = crate::config::BrowseMode::Off;
        let state = Arc::new(
            ServerState::new_with_workspace(
                CacheBackend::InMemory,
                initial_cfg.clone(),
                Some(dir_a.path().to_path_buf()),
            )
            .expect("state"),
        );
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({
            "capabilities": {},
            "workspaceFolders": [{ "uri": format!("file://{}", dir_b.path().display()), "name": "b" }]
        }));
        harness.shutdown();
        assert_eq!(
            state.current_config().browse.mode,
            crate::config::BrowseMode::CodeLens,
            "semantically invalid config on workspace switch must reset stale config to default"
        );

        // Switching to a workspace with a valid config applies that config cleanly.
        let dir_c = tempfile::tempdir().expect("dir_c");
        let zed_c = dir_c.path().join(".zed");
        std::fs::create_dir_all(&zed_c).expect("mkdir .zed c");
        std::fs::write(
            zed_c.join("rstrans.json"),
            r#"{ "browse": { "mode": "inlayHint" }, "languages": { "target": "fr" } }"#,
        )
        .expect("write valid c");
        let state2 = Arc::new(
            ServerState::new_with_workspace(
                CacheBackend::InMemory,
                initial_cfg,
                Some(dir_a.path().to_path_buf()),
            )
            .expect("state2"),
        );
        let mut h2 = MemServerHarness::start(Arc::clone(&state2));
        h2.initialize(json!({
            "capabilities": {},
            "workspaceFolders": [{ "uri": format!("file://{}", dir_c.path().display()), "name": "c" }]
        }));
        // CodeLensResolve passes through valid CodeLens unchanged.
        let lens = json!({
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 5 } },
            "command": { "title": "译文", "command": SHOW_TRANSLATION_COMMAND, "arguments": ["src", "译文"] }
        });
        let resolved = h2.req(CodeLensResolve::METHOD, lens.clone());
        assert_eq!(resolved.result, Some(lens));
        h2.shutdown();
        assert_eq!(
            state2.current_config().browse.mode,
            crate::config::BrowseMode::InlayHint
        );
        assert_eq!(state2.current_config().languages.target, "fr");
    }

    #[test]
    fn in_flight_request_cancelled_on_shutdown_emits_no_post_exit_response() {
        let rt = Runtime::new().expect("tokio runtime");
        let mock = rt.block_on(async {
            let srv = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/v1/chat/completions"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(500))
                        .set_body_json(json!({
                            "choices": [{ "message": { "content": "关闭取消译文" } }]
                        })),
                )
                .mount(&srv)
                .await;
            srv
        });

        let cfg = crate::test_support::mock_openai_config(format!("{}/v1", mock.uri()));
        let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("state"));
        let mut harness = MemServerHarness::start(Arc::clone(&state));
        harness.initialize(json!({ "capabilities": {} }));

        let uri = "file:///tmp/shutdown_inflight.rs";
        harness.notify(
            DidOpenTextDocument::METHOD,
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": "// Slow comment cancelled by shutdown\n"
                }
            }),
        );

        let _hover_id = harness.send_req(
            HoverRequest::METHOD,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": 0, "character": 5 }
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.in_flight.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            state.in_flight.len(),
            1,
            "hover request must be in flight before shutdown"
        );

        let shutdown_resp = harness.req("shutdown", Value::Null);
        assert!(shutdown_resp.error.is_none());
        harness.notify("exit", Value::Null);
        harness
            .handle
            .take()
            .expect("server thread handle")
            .join()
            .expect("server thread joined cleanly");

        assert!(
            harness.conn.receiver.try_recv().is_err(),
            "in-flight request cancelled on shutdown must not emit any post-exit response"
        );
    }
}
