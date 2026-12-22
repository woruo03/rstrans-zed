//! Standalone LSP server (`rstrans-lsp`) implementing `hover`, `inlayHint`, and `codeLens`.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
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
    InlayHintRefreshRequest, InlayHintRequest, InlayHintResolveRequest, Request as _,
    ShowMessageRequest,
};
use lsp_types::{
    CodeLensOptions, ExecuteCommandOptions, HoverProviderCapability, InitializeParams,
    InlayHintOptions, InlayHintServerCapabilities, MessageActionItem, MessageType, OneOf,
    ServerCapabilities, ShowMessageParams, ShowMessageRequestParams, TextDocumentSyncCapability,
    TextDocumentSyncKind, WorkDoneProgressOptions,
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
    ConfigSource, ZedConfig, default_cache_db_path, file_uri_to_path, load_config,
    load_config_for_workspace, resolve_for_lsp_update,
};
use crate::doc::DocumentManager;
use crate::features::code_lens::{
    SHOW_TRANSLATION_COMMAND, handle_code_lens, handle_code_lens_resolve,
};
use crate::features::hover::handle_hover;
use crate::features::inlay_hint::{handle_inlay_hint, handle_inlay_hint_resolve};
use crate::store::CacheStoreAdapter;

/// LSP command ID to clear both in-memory LRU and SQLite translation caches.
pub const CLEAR_CACHE_COMMAND: &str = "rstrans.clearCache";
/// LSP command ID to display cache statistics and database path.
pub const CACHE_STATS_COMMAND: &str = "rstrans.cacheStats";
/// LSP command ID to reload configuration from disk (`.zed/rstrans.json` / `settings.json`).
pub const RELOAD_CONFIG_COMMAND: &str = "rstrans.reloadConfig";

/// Shared state for the standalone `rstrans-lsp` server.
pub struct ServerState {
    pub(crate) docs: DocumentManager,
    pub(crate) engine: TranslationEngine,
    pub(crate) cache: TranslationCache,
    config: RwLock<Arc<ZedConfig>>,
    workspace_root: RwLock<Option<PathBuf>>,
    in_flight: DashMap<RequestId, Arc<CancellationToken>>,
    next_server_req_id: AtomicI32,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ServerState>();
};

fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ServerState {
    /// Construct server state with the given cache backend and initial [`ZedConfig`].
    ///
    /// # Errors
    /// Returns an error if `initial_config` fails validation, the translation cache cannot be
    /// opened, or the translation engine fails to initialize.
    pub fn new(cache_backend: CacheBackend, initial_config: ZedConfig) -> Result<Self> {
        let runtime_cfg = initial_config.to_runtime_config()?;
        let cache = TranslationCache::open(cache_backend, runtime_cfg.cache.clone())
            .map_err(|err| anyhow::anyhow!("failed to open translation cache: {err}"))?;
        let store = Arc::new(CacheStoreAdapter::new(cache.clone()));
        let engine = TranslationEngine::new(runtime_cfg, store)
            .map_err(|err| anyhow::anyhow!("failed to initialize translation engine: {err}"))?;

        Ok(Self {
            docs: DocumentManager::new(),
            engine,
            cache,
            config: RwLock::new(Arc::new(initial_config)),
            workspace_root: RwLock::new(std::env::current_dir().ok()),
            in_flight: DashMap::new(),
            next_server_req_id: AtomicI32::new(1),
        })
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        read_lock(&self.workspace_root).clone()
    }

    fn set_workspace_root(&self, root: Option<PathBuf>) {
        if let Some(path) = root {
            *write_lock(&self.workspace_root) = Some(path);
        }
    }

    /// Cheap O(1) atomic-refcount snapshot of the active configuration (zero deep-clone).
    fn current_config(&self) -> Arc<ZedConfig> {
        Arc::clone(&read_lock(&self.config))
    }

    fn apply_config(&self, next: ZedConfig) -> Result<()> {
        let runtime_cfg = next.to_runtime_config()?;
        self.engine
            .update_config(runtime_cfg)
            .map_err(|err| anyhow::anyhow!("failed to hot-reload engine config: {err}"))?;
        let next_merge = next.extract.merge_adjacent_line_comments;
        let mut guard = write_lock(&self.config);
        let prev_merge = guard.extract.merge_adjacent_line_comments;
        *guard = Arc::new(next);
        drop(guard);
        if next_merge != prev_merge {
            self.docs.reextract_all(merge_mode(next_merge));
        }
        tracing::info!("rstrans-lsp configuration reloaded");
        Ok(())
    }

    fn next_request_id(&self) -> RequestId {
        let id = self.next_server_req_id.fetch_add(1, Ordering::Relaxed);
        RequestId::from(format!("rstrans-srv-{id}"))
    }
}

/// Build the advertised LSP [`ServerCapabilities`] for Zed.
pub fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(
            TextDocumentSyncKind::INCREMENTAL,
        )),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        inlay_hint_provider: Some(OneOf::Right(InlayHintServerCapabilities::Options(
            InlayHintOptions {
                work_done_progress_options: WorkDoneProgressOptions::default(),
                resolve_provider: Some(true),
            },
        ))),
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
    let (cfg, source) = load_config().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "failed to load config, falling back to defaults");
        (ZedConfig::default(), ConfigSource::Default)
    });
    tracing::info!(?source, "loaded initial rstrans-lsp config");

    let db_path = default_cache_db_path();
    let state = Arc::new(ServerState::new(CacheBackend::Persistent(db_path), cfg)?);
    let rt = Runtime::new().context("failed to start tokio runtime")?;

    run_connection(&connection, &state, &rt)?;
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
    let init_params_val = connection.initialize(caps)?;
    if let Ok(init_params) = serde_json::from_value::<InitializeParams>(init_params_val) {
        state.set_workspace_root(extract_workspace_root(&init_params));
        let opts = init_params.initialization_options.unwrap_or(Value::Null);
        let ws = state.workspace_root();
        if let Ok((resolved, source)) = resolve_for_lsp_update(ws.as_deref(), opts)
            && source != ConfigSource::Default
        {
            tracing::info!(?source, "resolved rstrans-lsp config on initialize");
            if let Err(err) = state.apply_config(resolved) {
                tracing::warn!(error = %err, "ignoring invalid initialize config");
            }
        }
    }

    for msg in &connection.receiver {
        match msg {
            Message::Request(req) => {
                if connection.handle_shutdown(&req)? {
                    break;
                }
                dispatch_request(req, state, connection, rt);
            }
            Message::Notification(notif) => {
                handle_notification(notif, state, connection);
            }
            Message::Response(_resp) => {
                // Server-initiated requests (e.g. showMessageRequest) require no further action.
            }
        }
    }

    for entry in &state.in_flight {
        entry.value().cancel();
    }
    Ok(())
}

const fn merge_mode(enabled: bool) -> MergeLineComments {
    if enabled {
        MergeLineComments::Enabled
    } else {
        MergeLineComments::Disabled
    }
}

fn workspace_refresh_messages(state: &ServerState) -> [Message; 2] {
    [InlayHintRefreshRequest::METHOD, CodeLensRefresh::METHOD].map(|method| {
        Message::Request(Request {
            id: state.next_request_id(),
            method: method.to_owned(),
            params: Value::Null,
        })
    })
}

fn handle_notification(notif: Notification, state: &Arc<ServerState>, connection: &Connection) {
    match notif.method.as_str() {
        DidOpenTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidOpenTextDocumentParams>(notif.params)
            {
                let cfg = state.current_config();
                state.docs.open(
                    params.text_document.uri.to_string(),
                    params.text_document.version,
                    params.text_document.language_id,
                    params.text_document.text,
                    cfg.extract.max_file_size_bytes,
                    merge_mode(cfg.extract.merge_adjacent_line_comments),
                );
            }
        }
        DidChangeTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidChangeTextDocumentParams>(notif.params)
            {
                let cfg = state.current_config();
                state.docs.apply_changes(
                    params.text_document.uri.as_str(),
                    params.text_document.version,
                    &params.content_changes,
                    cfg.extract.max_file_size_bytes,
                    merge_mode(cfg.extract.merge_adjacent_line_comments),
                );
            }
        }
        DidCloseTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidCloseTextDocumentParams>(notif.params)
            {
                state.docs.close(params.text_document.uri.as_str());
            }
        }
        DidChangeConfiguration::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidChangeConfigurationParams>(notif.params)
            {
                let ws = state.workspace_root();
                match resolve_for_lsp_update(ws.as_deref(), params.settings) {
                    Ok((resolved, source)) => {
                        tracing::info!(?source, "reloaded rstrans-lsp config");
                        match state.apply_config(resolved) {
                            Ok(()) => {
                                for msg in workspace_refresh_messages(state) {
                                    let _ = connection.sender.send(msg);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "ignoring invalid didChangeConfiguration update");
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "ignoring malformed didChangeConfiguration update");
                    }
                }
            }
        }
        Cancel::METHOD => {
            if let Ok(params) = serde_json::from_value::<lsp_types::CancelParams>(notif.params) {
                let id = match params.id {
                    lsp_types::NumberOrString::Number(n) => RequestId::from(n),
                    lsp_types::NumberOrString::String(s) => RequestId::from(s),
                };
                if let Some((_, token)) = state.in_flight.remove(&id) {
                    token.cancel();
                }
            }
        }
        _ => {}
    }
}

fn spawn_cancellable_request<P, R, F, Fut>(
    id: RequestId,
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
    let Ok(params) = serde_json::from_value::<P>(raw_params) else {
        let _ = sender.send(Message::Response(Response::new_ok(id, Value::Null)));
        return;
    };
    let cancel = Arc::new(CancellationToken::new());
    state.in_flight.insert(id.clone(), Arc::clone(&cancel));
    let state = Arc::clone(state);
    rt.spawn(async move {
        let cfg = state.current_config();
        let res = handler(params, Arc::clone(&state), cfg, (*cancel).clone()).await;
        state
            .in_flight
            .remove_if(&id, |_, v| Arc::ptr_eq(v, &cancel));
        let resp = if cancel.is_cancelled() {
            Response::new_err(
                id,
                lsp_server::ErrorCode::RequestCanceled as i32,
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
                params,
                state,
                connection,
                rt,
                |p, st, cfg, cancel| async move {
                    handle_inlay_hint(&p, &st.docs, &st.engine, &cfg, cancel).await
                },
            );
        }
        InlayHintResolveRequest::METHOD => {
            spawn_cancellable_request::<lsp_types::InlayHint, _, _, _>(
                id,
                params,
                state,
                connection,
                rt,
                |hint, st, cfg, cancel| async move {
                    handle_inlay_hint_resolve(hint, &st.engine, &cfg, cancel).await
                },
            );
        }
        CodeLensRequest::METHOD => {
            spawn_cancellable_request::<lsp_types::CodeLensParams, _, _, _>(
                id,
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
            spawn_cancellable_request::<lsp_types::CodeLens, _, _, _>(
                id,
                params,
                state,
                connection,
                rt,
                |lens, st, cfg, cancel| async move {
                    handle_code_lens_resolve(lens, &st.engine, &cfg, cancel).await
                },
            );
        }
        ExecuteCommand::METHOD => {
            handle_execute_command(params, id, state, connection, rt);
        }
        _ => {
            let _ = connection.sender.send(Message::Response(Response::new_err(
                id,
                lsp_server::ErrorCode::MethodNotFound as i32,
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
    let Ok(params) = serde_json::from_value::<lsp_types::ExecuteCommandParams>(raw_params) else {
        let _ = connection
            .sender
            .send(Message::Response(Response::new_ok(id, Value::Null)));
        return;
    };

    match params.command.as_str() {
        SHOW_TRANSLATION_COMMAND => exec_show_translation(&params.arguments, id, state, connection),
        CLEAR_CACHE_COMMAND => exec_clear_cache(id, state, connection, rt),
        CACHE_STATS_COMMAND => exec_cache_stats(id, state, connection, rt),
        RELOAD_CONFIG_COMMAND => exec_reload_config(id, state, connection),
        _ => {
            let _ = connection
                .sender
                .send(Message::Response(Response::new_ok(id, Value::Null)));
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
    let card_msg = if original.is_empty() {
        translated.to_owned()
    } else {
        format!("---\n\n{translated}\n\n---\n\n{original}")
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
                    lsp_server::ErrorCode::InternalError as i32,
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
    rt.spawn(async move {
        let resp = match cache.stats().await {
            Ok(report) => {
                let text = format!(
                    "RsTrans cache: memory={} disk={} hits={} misses={} db={}",
                    report.memory_entries,
                    report.disk_entries,
                    report.hits,
                    report.misses,
                    default_cache_db_path().display()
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
                    lsp_server::ErrorCode::InternalError as i32,
                    err.to_string(),
                )
            }
        };
        let _ = sender.send(Message::Response(resp));
    });
}

fn exec_reload_config(id: RequestId, state: &Arc<ServerState>, connection: &Connection) {
    let ws = state.workspace_root();
    let resp = match load_config_for_workspace(ws.as_deref())
        .and_then(|(resolved, source)| state.apply_config(resolved).map(|()| source))
    {
        Ok(source) => {
            for msg in workspace_refresh_messages(state) {
                let _ = connection.sender.send(msg);
            }
            if let Some(msg) = show_message_notification(
                MessageType::INFO,
                format!("RsTrans: reloaded config from {source:?}."),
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
                lsp_server::ErrorCode::InternalError as i32,
                err.to_string(),
            )
        }
    };
    let _ = connection.sender.send(Message::Response(resp));
}

#[expect(
    deprecated,
    reason = "fallback to legacy LSP root_uri/root_path when workspace_folders is absent"
)]
fn extract_workspace_root(params: &InitializeParams) -> Option<PathBuf> {
    if let Some(folders) = &params.workspace_folders
        && let Some(first) = folders.first()
        && let Some(path) = file_uri_to_path(first.uri.as_str())
    {
        return Some(path);
    }
    if let Some(root_uri) = &params.root_uri
        && let Some(path) = file_uri_to_path(root_uri.as_str())
    {
        return Some(path);
    }
    params.root_path.as_ref().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{Uri, WorkspaceFolder};
    use std::str::FromStr;

    #[test]
    fn advertises_incremental_sync_hover_inlay_codelens_and_command() {
        let caps = server_capabilities();
        assert_eq!(
            caps.text_document_sync,
            Some(TextDocumentSyncCapability::Kind(
                TextDocumentSyncKind::INCREMENTAL
            ))
        );
        assert!(caps.hover_provider.is_some());
        assert!(caps.inlay_hint_provider.is_some());
        assert!(caps.code_lens_provider.is_some());
        let cmd = caps.execute_command_provider.expect("executeCommand");
        assert_eq!(
            cmd.commands,
            vec![
                SHOW_TRANSLATION_COMMAND.to_owned(),
                CLEAR_CACHE_COMMAND.to_owned(),
                CACHE_STATS_COMMAND.to_owned(),
                RELOAD_CONFIG_COMMAND.to_owned(),
            ]
        );
    }

    #[test]
    #[allow(deprecated)]
    fn extracts_workspace_root_with_workspace_folders_precedence() {
        let params = InitializeParams {
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: Uri::from_str("file:///home/dev/project%20a").expect("uri"),
                name: "project a".to_owned(),
            }]),
            root_uri: Some(Uri::from_str("file:///home/dev/fallback").expect("uri")),
            ..InitializeParams::default()
        };
        assert_eq!(
            extract_workspace_root(&params),
            Some(PathBuf::from("/home/dev/project a"))
        );

        let fallback_only = InitializeParams {
            root_uri: Some(Uri::from_str("file:///home/dev/fallback").expect("uri")),
            ..InitializeParams::default()
        };
        assert_eq!(
            extract_workspace_root(&fallback_only),
            Some(PathBuf::from("/home/dev/fallback"))
        );
    }

    #[test]
    fn apply_config_reextracts_open_documents_when_merge_setting_toggles() {
        let mut cfg = ZedConfig::default();
        cfg.extract.merge_adjacent_line_comments = true;
        let state = ServerState::new(CacheBackend::InMemory, cfg.clone()).expect("server state");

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
}
