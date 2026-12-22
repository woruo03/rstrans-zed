//! Linux-native transparent stdio LSP proxy (`rstrans-lsp proxy -- <server> [args...]`).

pub mod intercept;

use std::ffi::OsString;
use std::io::Write as _;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rstrans_cache::{CacheBackend, TranslationCache};
use rstrans_engine::TranslationEngine;
use serde_json::Value;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use std::sync::atomic::Ordering;

use crate::config::{ConfigPaths, ZedConfig, default_cache_db_path, file_uri_to_path, load_config};
use crate::proxy::intercept::{ProxyInterceptor, RpcId};
use crate::store::CacheStoreAdapter;

const CHANNEL_CAPACITY: usize = 256;
/// Safety cap on a single LSP frame body (64 MiB) to prevent OOM on corrupt headers.
const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Grace period to flush queued outbound frames before aborting writer tasks on shutdown.
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Spawn the target language server on Linux (with `PR_SET_PDEATHSIG(SIGKILL)` orphan protection)
/// and transparently proxy LSP frames between Zed (`stdin`/`stdout`) and the child process.
///
/// # Errors
/// Returns an error if `target` is empty, configuration/cache/engine initialization fails,
/// spawning the child language server fails, or the proxy I/O loop exits with an error.
pub async fn run_proxy(target: Vec<OsString>) -> Result<()> {
    let Some((program, args)) = target.split_first() else {
        bail!("proxy requires a target language server command after `--`");
    };

    let (cfg, source) = load_config().unwrap_or_else(|err| {
        tracing::warn!(error = %err, "proxy failed to load config, falling back to defaults");
        (ZedConfig::default(), crate::config::ConfigSource::Default)
    });
    tracing::info!(?source, program = ?program, "starting rstrans-lsp proxy");

    let runtime_cfg = cfg.to_runtime_config()?;
    let cache = TranslationCache::open(
        CacheBackend::Persistent(default_cache_db_path()),
        runtime_cfg.cache.clone(),
    )
    .map_err(|err| anyhow::anyhow!("failed to open shared translation cache: {err}"))?;
    let engine = TranslationEngine::new(runtime_cfg, Arc::new(CacheStoreAdapter::new(cache)))
        .map_err(|err| anyhow::anyhow!("failed to initialize translation engine: {err}"))?;
    let paths = ConfigPaths::discover(std::env::current_dir().ok().as_deref());
    let interceptor = Arc::new(ProxyInterceptor::with_config_paths(engine, cfg, paths));

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    // SAFETY: `pre_exec` runs between `fork` and `exec` in the child process; `prctl` is
    // async-signal-safe on Linux and guarantees no orphan `rust-analyzer`/`clangd`/`gopls`
    // survives if Zed terminates the proxy abruptly.
    #[expect(
        unsafe_code,
        reason = "Linux PR_SET_PDEATHSIG in pre_exec prevents orphan child LSP"
    )]
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn target LSP {}", program.display()))?;
    let child_stdin = child.stdin.take().context("child stdin unavailable")?;
    let child_stdout = child.stdout.take().context("child stdout unavailable")?;

    let client_in = tokio::io::stdin();
    let client_out = tokio::io::stdout();

    let res = run_proxy_io(
        client_in,
        client_out,
        child_stdin,
        child_stdout,
        interceptor,
    )
    .await;

    let _ = child.start_kill();
    let _ = child.wait().await;
    res
}

/// Core bidirectional LSP proxy loop decoupled from OS stdio/process handles for E2E testing.
///
/// # Errors
/// Returns an error if reading or writing LSP frames fails on either stream or a reader task panics.
pub async fn run_proxy_io<CI, CO, SI, SO>(
    client_in: CI,
    client_out: CO,
    server_in: SI,
    server_out: SO,
    interceptor: Arc<ProxyInterceptor>,
) -> Result<()>
where
    CI: tokio::io::AsyncRead + Unpin + Send + 'static,
    CO: AsyncWrite + Unpin + Send + 'static,
    SI: AsyncWrite + Unpin + Send + 'static,
    SO: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (to_server_tx, mut to_server_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
    let (to_client_tx, mut to_client_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);

    let mut writer_to_server = tokio::spawn(async move {
        let mut out = server_in;
        while let Some(payload) = to_server_rx.recv().await {
            if write_lsp_frame(&mut out, &payload).await.is_err() {
                break;
            }
        }
        let _ = out.shutdown().await;
    });

    let mut writer_to_client = tokio::spawn(async move {
        let mut out = client_out;
        while let Some(payload) = to_client_rx.recv().await {
            if write_lsp_frame(&mut out, &payload).await.is_err() {
                break;
            }
        }
        let _ = out.shutdown().await;
    });

    let up_interceptor = Arc::clone(&interceptor);
    let mut uplink = tokio::spawn(async move {
        let mut reader = BufReader::new(client_in);
        let mut line_buf = String::with_capacity(64);
        loop {
            match read_lsp_frame_with_buf(&mut reader, &mut line_buf).await {
                Ok(Some(raw)) => {
                    let outbound = handle_uplink_frame(&up_interceptor, raw);
                    if to_server_tx.send(outbound).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::debug!(error = %err, "proxy uplink frame reader stopped");
                    break;
                }
            }
        }
    });

    let down_interceptor = Arc::clone(&interceptor);
    let mut downlink = tokio::spawn(async move {
        let mut reader = BufReader::new(server_out);
        let mut line_buf = String::with_capacity(64);
        loop {
            match read_lsp_frame_with_buf(&mut reader, &mut line_buf).await {
                Ok(Some(raw)) => {
                    handle_downlink_frame(&down_interceptor, raw, &to_client_tx).await;
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::debug!(error = %err, "proxy downlink frame reader stopped");
                    break;
                }
            }
        }
    });

    tokio::select! {
        _ = &mut uplink => {
            downlink.abort();
        }
        _ = &mut downlink => {
            uplink.abort();
        }
    }

    // Allow writers a brief grace window to flush already-queued frames (e.g. `exit` or final response).
    if tokio::time::timeout(WRITER_DRAIN_TIMEOUT, &mut writer_to_server)
        .await
        .is_err()
    {
        writer_to_server.abort();
    }
    if tokio::time::timeout(WRITER_DRAIN_TIMEOUT, &mut writer_to_client)
        .await
        .is_err()
    {
        writer_to_client.abort();
    }
    Ok(())
}

/// Inspect an uplink (Zed -> backend LSP) frame with short-circuit zero-parse passthrough.
fn handle_uplink_frame(interceptor: &ProxyInterceptor, raw: Vec<u8>) -> Vec<u8> {
    let track_hover = interceptor.current_config().proxy.translate_hover;
    let check_init = !interceptor.initialized_seen.load(Ordering::Relaxed)
        && contains_bytes(&raw, b"\"initialize\"");
    let check_did_change_cfg = contains_bytes(&raw, b"\"workspace/didChangeConfiguration\"");
    let needs_parse = check_init
        || check_did_change_cfg
        || (track_hover && contains_bytes(&raw, b"\"textDocument/hover\""))
        || (!interceptor.hover_cancels.is_empty() && contains_bytes(&raw, b"\"$/cancelRequest\""))
        || (!interceptor.diag_originals.is_empty()
            && contains_bytes(&raw, b"\"textDocument/codeAction\""))
        || ((!interceptor.diag_originals.is_empty() || !interceptor.diag_generations.is_empty())
            && contains_bytes(&raw, b"\"textDocument/didClose\""));

    if !needs_parse {
        return raw;
    }

    let Ok(mut msg) = serde_json::from_slice::<Value>(&raw) else {
        return raw;
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return raw;
    };

    match method {
        "initialize" => {
            interceptor.initialized_seen.store(true, Ordering::Relaxed);
            if let Some(root) = extract_proxy_workspace_root(&msg) {
                interceptor.set_workspace_root(&root);
            }
            raw
        }
        "workspace/didChangeConfiguration" => {
            interceptor.reload_config();
            raw
        }
        "textDocument/hover" if track_hover => {
            if let Some(id_key) = msg.get("id").and_then(RpcId::from_json) {
                interceptor
                    .hover_cancels
                    .insert(id_key, Arc::new(CancellationToken::new()));
            }
            raw
        }
        "$/cancelRequest" => {
            if let Some(id_key) = msg
                .get("params")
                .and_then(|p| p.get("id"))
                .and_then(RpcId::from_json)
                && let Some((_, token)) = interceptor.hover_cancels.remove(&id_key)
            {
                token.cancel();
            }
            raw
        }
        "textDocument/codeAction" => {
            if interceptor.restore_code_action_diagnostics(&mut msg)
                && let Ok(patched) = serde_json::to_vec(&msg)
            {
                return patched;
            }
            raw
        }
        "textDocument/didClose" => {
            if let Some(uri) = msg
                .get("params")
                .and_then(|p| p.get("textDocument"))
                .and_then(|td| td.get("uri"))
                .and_then(Value::as_str)
            {
                interceptor.diag_originals.remove(uri);
                interceptor.diag_generations.remove(uri);
            }
            raw
        }
        _ => raw,
    }
}

/// Inspect a downlink (backend LSP -> Zed) frame with short-circuit zero-parse passthrough.
async fn handle_downlink_frame(
    interceptor: &Arc<ProxyInterceptor>,
    raw: Vec<u8>,
    to_client: &mpsc::Sender<Vec<u8>>,
) {
    let cfg = interceptor.current_config();
    let has_pending_hovers = !interceptor.hover_cancels.is_empty();
    let maybe_diag = (cfg.proxy.translate_diagnostics
        || !interceptor.diag_originals.is_empty()
        || !interceptor.diag_generations.is_empty())
        && contains_bytes(&raw, b"\"textDocument/publishDiagnostics\"");

    if !maybe_diag && !has_pending_hovers {
        let _ = to_client.send(raw).await;
        return;
    }

    let Ok(msg) = serde_json::from_slice::<Value>(&raw) else {
        let _ = to_client.send(raw).await;
        return;
    };

    // Case 1: publishDiagnostics notification -> phase-1 immediate passthrough + phase-2 async update.
    if maybe_diag
        && msg.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
    {
        let _ = to_client.send(raw).await;
        interceptor.spawn_diagnostics_translation(msg, to_client.clone());
        return;
    }

    // Case 2: response matching a tracked `textDocument/hover` request ID.
    // Keep the token registered while translation runs so late `$/cancelRequest` cancels it,
    // and fast-path `result: null` / error responses inline without spawning a task.
    if has_pending_hovers
        && msg.get("method").is_none()
        && let Some(id_key) = msg.get("id").and_then(RpcId::from_json)
        && let Some(cancel) = interceptor
            .hover_cancels
            .get(&id_key)
            .map(|entry| Arc::clone(entry.value()))
    {
        if !cfg.proxy.translate_hover || msg.get("result").is_none_or(Value::is_null) {
            interceptor
                .hover_cancels
                .remove_if(&id_key, |_, v| Arc::ptr_eq(v, &cancel));
            let _ = to_client.send(raw).await;
            return;
        }
        let interceptor_clone = Arc::clone(interceptor);
        let to_client = to_client.clone();
        tokio::spawn(async move {
            let outbound = interceptor_clone
                .translate_hover_response((*cancel).clone(), msg)
                .await
                .and_then(|patched| serde_json::to_vec(&patched).ok())
                .unwrap_or(raw);
            interceptor_clone
                .hover_cancels
                .remove_if(&id_key, |_, v| Arc::ptr_eq(v, &cancel));
            let _ = to_client.send(outbound).await;
        });
        return;
    }

    let _ = to_client.send(raw).await;
}

/// Read a single `Content-Length`-framed LSP JSON-RPC payload. Returns `Ok(None)` on clean EOF.
///
/// # Errors
/// Returns an error on unexpected EOF mid-frame, missing/invalid `Content-Length`, frame sizes
/// exceeding `MAX_LSP_FRAME_BYTES`, or underlying I/O errors.
pub async fn read_lsp_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut line = String::with_capacity(64);
    read_lsp_frame_with_buf(reader, &mut line).await
}

/// Read a single LSP frame reusing a caller-owned header line buffer (zero header alloc per frame).
async fn read_lsp_frame_with_buf<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut String,
) -> Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header_line = false;

    loop {
        line.clear();
        let n = reader.read_line(line).await?;
        if n == 0 {
            if saw_header_line {
                bail!("unexpected EOF while reading LSP headers");
            }
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        saw_header_line = true;
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .context("invalid Content-Length header")?,
            );
        }
    }

    let len = content_length.context("missing Content-Length header")?;
    if len > MAX_LSP_FRAME_BYTES {
        bail!("LSP frame length {len} exceeds maximum allowed {MAX_LSP_FRAME_BYTES} bytes");
    }
    let mut buf = vec![0_u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

/// Write a single `Content-Length`-framed LSP JSON-RPC payload and flush without heap allocation.
///
/// # Errors
/// Returns an error if formatting the header or writing/flushing to `writer` fails.
pub async fn write_lsp_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    let mut header_buf = [0_u8; 48];
    let header_len = {
        let mut cursor = std::io::Cursor::new(&mut header_buf[..]);
        write!(cursor, "Content-Length: {}\r\n\r\n", payload.len())?;
        usize::try_from(cursor.position()).unwrap_or(0)
    };
    writer.write_all(&header_buf[..header_len]).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

fn extract_proxy_workspace_root(msg: &Value) -> Option<std::path::PathBuf> {
    let params = msg.get("params")?;
    if let Some(uri) = params
        .get("workspaceFolders")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|f| f.get("uri"))
        .and_then(Value::as_str)
        && let Some(path) = file_uri_to_path(uri)
    {
        return Some(path);
    }
    if let Some(uri) = params.get("rootUri").and_then(Value::as_str)
        && let Some(path) = file_uri_to_path(uri)
    {
        return Some(path);
    }
    params
        .get("rootPath")
        .and_then(Value::as_str)
        .map(std::path::PathBuf::from)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return false;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let mut i = 0;
    let max_start = haystack.len() - needle.len();
    while i <= max_start {
        let Some(rel) = haystack[i..=max_start].iter().position(|&b| b == first) else {
            return false;
        };
        let pos = i + rel;
        if haystack[pos + 1..pos + needle.len()] == *rest {
            return true;
        }
        i = pos + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lsp_frame_write_and_read_round_trips_with_extra_headers() {
        let payload = br#"{"jsonrpc":"2.0","id":1,"method":"textDocument/hover"}"#;
        let mut wire = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        wire.extend_from_slice(payload);

        let mut reader = BufReader::new(wire.as_slice());
        let decoded = read_lsp_frame(&mut reader)
            .await
            .expect("read")
            .expect("some frame");
        assert_eq!(decoded, payload);
        assert!(read_lsp_frame(&mut reader).await.expect("eof").is_none());
    }

    #[tokio::test]
    async fn read_lsp_frame_rejects_oversized_and_invalid_content_length() {
        let oversized = b"Content-Length: 999999999\r\n\r\n";
        let err = read_lsp_frame(&mut BufReader::new(oversized.as_slice()))
            .await
            .expect_err("must reject oversized");
        assert!(err.to_string().contains("exceeds maximum allowed"));

        let non_numeric = b"Content-Length: abc\r\n\r\n";
        let err2 = read_lsp_frame(&mut BufReader::new(non_numeric.as_slice()))
            .await
            .expect_err("must reject invalid number");
        assert!(err2.to_string().contains("invalid Content-Length"));
    }

    #[test]
    fn uplink_tracks_and_cancels_hover_without_leaking_when_disabled() {
        let mut cfg = ZedConfig::default();
        cfg.proxy.translate_hover = false;
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = ProxyInterceptor::new(engine.clone(), cfg);

        let hover_raw =
            br#"{"jsonrpc":"2.0","id":9,"method":"textDocument/hover","params":{}}"#.to_vec();
        assert_eq!(
            handle_uplink_frame(&interceptor, hover_raw.clone()),
            hover_raw
        );
        assert!(interceptor.hover_cancels.is_empty());

        // When enabled, hover inserts a token and $/cancelRequest cancels & removes it.
        let enabled_interceptor = ProxyInterceptor::new(engine, ZedConfig::default());
        handle_uplink_frame(&enabled_interceptor, hover_raw);
        let token = Arc::clone(
            enabled_interceptor
                .hover_cancels
                .get(&RpcId::Num(9))
                .expect("tracked")
                .value(),
        );
        assert!(!token.is_cancelled());

        let cancel_raw =
            br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":9}}"#.to_vec();
        handle_uplink_frame(&enabled_interceptor, cancel_raw);
        assert!(token.is_cancelled());
        assert!(enabled_interceptor.hover_cancels.is_empty());

        // didClose cleans up diagnostic state for the closed URI.
        enabled_interceptor
            .diag_generations
            .insert("file:///tmp/closed.rs".to_owned(), 3);
        let close_raw = br#"{"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":"file:///tmp/closed.rs"}}}"#.to_vec();
        handle_uplink_frame(&enabled_interceptor, close_raw);
        assert!(enabled_interceptor.diag_generations.is_empty());
    }

    #[tokio::test]
    async fn downlink_null_hover_fast_path_cleans_tracking_without_spawning() {
        let cfg = ZedConfig::default();
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));

        let hover_req =
            br#"{"jsonrpc":"2.0","id":77,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req);
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(77)));

        let (tx, mut rx) = mpsc::channel(4);
        let null_resp = br#"{"jsonrpc":"2.0","id":77,"result":null}"#.to_vec();
        handle_downlink_frame(&interceptor, null_resp.clone(), &tx).await;
        assert!(interceptor.hover_cancels.is_empty());
        assert_eq!(rx.recv().await.expect("frame"), null_resp);
    }

    #[tokio::test]
    async fn late_cancel_request_cancels_in_flight_hover_translation_and_forwards_original() {
        use rstrans_protocol::config::{ProviderConfig, ProviderType};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_json(serde_json::json!({
                        "choices": [{ "message": { "content": "不应返回此译文" } }]
                    })),
            )
            .mount(&mock)
            .await;

        let mut cfg = ZedConfig {
            providers: vec![ProviderConfig {
                id: "mock".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some(format!("{}/v1", mock.uri())),
                model: Some("test".to_owned()),
                api_key_secret: None,
                api_key_env: None,
                api_key: Some("k".to_owned()),
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            }],
            ..ZedConfig::default()
        };
        cfg.proxy.hover_timeout_ms = 2_000;
        let rt_cfg = cfg.to_runtime_config().expect("rt cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));

        // 1. Track hover request #99 on uplink.
        let hover_req =
            br#"{"jsonrpc":"2.0","id":99,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req);
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(99)));

        // 2. Backend replies with hover doc -> spawns slow translation.
        let (tx, mut rx) = mpsc::channel(4);
        let hover_resp = br#"{"jsonrpc":"2.0","id":99,"result":{"contents":{"kind":"markdown","value":"Original doc."}}}"#.to_vec();
        handle_downlink_frame(&interceptor, hover_resp, &tx).await;

        // 3. Zed sends $/cancelRequest while translation is still in flight.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let cancel_notif =
            br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":99}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, cancel_notif);

        // 4. Client quickly receives original untranslated hover without waiting 400ms.
        let out = tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("cancelled hover must return promptly")
            .expect("payload");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Original doc."));
        assert!(!text.contains("不应返回此译文"));
        assert!(interceptor.hover_cancels.is_empty());
    }

    #[test]
    fn uplink_initialize_discovers_project_config_and_did_change_config_reloads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zed_dir = dir.path().join(".zed");
        std::fs::create_dir_all(&zed_dir).expect("mkdir");
        let standalone = zed_dir.join("rstrans.json");
        std::fs::write(
            &standalone,
            r#"{ "proxy": { "hoverContentMode": "prependAbove" } }"#,
        )
        .expect("write");

        let cfg = ZedConfig::default();
        let rt_cfg = cfg.to_runtime_config().expect("rt");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = ProxyInterceptor::new(engine, cfg);

        let init_req = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{ "uri": format!("file://{}", dir.path().display()), "name": "proj" }]
            }
        }))
        .expect("init json");
        let _ = handle_uplink_frame(&interceptor, init_req);
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            rstrans_protocol::config::HoverDisplayMode::PrependAbove
        );

        std::fs::write(
            &standalone,
            r#"{ "proxy": { "hoverContentMode": "replace" } }"#,
        )
        .expect("rewrite");
        let cfg_notif = br#"{"jsonrpc":"2.0","method":"workspace/didChangeConfiguration","params":{"settings":{}}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, cfg_notif);
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            rstrans_protocol::config::HoverDisplayMode::Replace
        );
    }

    #[tokio::test]
    async fn read_lsp_frame_handles_zero_length_and_rejects_truncated_header_or_body() {
        use tokio::io::BufReader;

        // Zero-length body is a valid frame boundary.
        let mut zero_reader = BufReader::new(&b"Content-Length: 0\r\n\r\n"[..]);
        let zero_frame = read_lsp_frame(&mut zero_reader)
            .await
            .expect("zero length valid")
            .expect("some frame");
        assert_eq!(zero_frame, Vec::<u8>::new());
        assert!(
            read_lsp_frame(&mut zero_reader)
                .await
                .expect("clean eof")
                .is_none()
        );

        // Unexpected EOF mid-header must return Err, not clean Ok(None).
        let mut mid_header = BufReader::new(&b"Content-Length: 12\r\n"[..]);
        let err = read_lsp_frame(&mut mid_header)
            .await
            .expect_err("mid-header EOF must error");
        assert!(
            err.to_string()
                .contains("unexpected EOF while reading LSP headers")
        );

        // Truncated body shorter than Content-Length must return Err.
        let mut short_body = BufReader::new(&b"Content-Length: 20\r\n\r\n{\"jsonrpc\":2}"[..]);
        assert!(
            read_lsp_frame(&mut short_body).await.is_err(),
            "truncated body must error"
        );
    }

    #[tokio::test]
    async fn downlink_evicts_hover_cancel_token_when_translate_hover_toggled_off_mid_flight() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_file = dir.path().join("rstrans.json");
        std::fs::write(&cfg_file, r#"{ "proxy": { "translateHover": true } }"#).expect("write");

        let paths = ConfigPaths {
            project_standalone: Some(cfg_file.clone()),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (cfg, _) = crate::config::load_config_from_paths(&paths).expect("load");
        let rt_cfg = cfg.to_runtime_config().expect("rt");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = Arc::new(ProxyInterceptor::with_config_paths(engine, cfg, paths));

        // 1. Track hover request #55 while translateHover is enabled.
        let hover_req =
            br#"{"jsonrpc":"2.0","id":55,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req);
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(55)));

        // 2. User disables translateHover via hot-reload before backend responds.
        std::fs::write(&cfg_file, r#"{ "proxy": { "translateHover": false } }"#).expect("write");
        assert!(interceptor.reload_config());
        assert!(!interceptor.current_config().proxy.translate_hover);

        // 3. Backend hover response arrives: must forward raw bytes AND evict token #55.
        let (tx, mut rx) = mpsc::channel(4);
        let raw_resp = br#"{"jsonrpc":"2.0","id":55,"result":{"contents":{"kind":"markdown","value":"Raw doc."}}}"#.to_vec();
        handle_downlink_frame(&interceptor, raw_resp.clone(), &tx).await;

        assert!(
            interceptor.hover_cancels.is_empty(),
            "hover_cancels entry must be evicted even when translate_hover was toggled off"
        );
        assert_eq!(rx.recv().await.expect("forwarded"), raw_resp);
    }

    #[test]
    fn uplink_cancel_request_still_cancels_in_flight_hover_after_translate_hover_toggled_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_file = dir.path().join("rstrans.json");
        std::fs::write(&cfg_file, r#"{ "proxy": { "translateHover": true } }"#).expect("write");

        let paths = ConfigPaths {
            project_standalone: Some(cfg_file.clone()),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (cfg, _) = crate::config::load_config_from_paths(&paths).expect("load");
        let rt_cfg = cfg.to_runtime_config().expect("rt");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = ProxyInterceptor::with_config_paths(engine, cfg, paths);

        let hover_req =
            br#"{"jsonrpc":"2.0","id":88,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req);
        let token = Arc::clone(
            interceptor
                .hover_cancels
                .get(&RpcId::Num(88))
                .expect("tracked")
                .value(),
        );

        std::fs::write(&cfg_file, r#"{ "proxy": { "translateHover": false } }"#).expect("write");
        assert!(interceptor.reload_config());

        let cancel_notif =
            br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":88}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, cancel_notif);
        assert!(
            token.is_cancelled(),
            "in-flight hover token must still be cancelled after translateHover toggled off"
        );
        assert!(interceptor.hover_cancels.is_empty());
    }

    #[tokio::test]
    async fn downlink_clears_stale_diagnostics_and_bumps_generation_after_translate_diagnostics_toggled_off()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_file = dir.path().join("rstrans.json");
        std::fs::write(
            &cfg_file,
            r#"{ "proxy": { "translateDiagnostics": false } }"#,
        )
        .expect("write");

        let paths = ConfigPaths {
            project_standalone: Some(cfg_file),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (cfg, _) = crate::config::load_config_from_paths(&paths).expect("load");
        let rt_cfg = cfg.to_runtime_config().expect("rt");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = Arc::new(ProxyInterceptor::with_config_paths(engine, cfg, paths));

        let uri = "file:///tmp/toggled_off.rs";
        interceptor.diag_generations.insert(uri.to_owned(), 1);
        interceptor.diag_originals.insert(
            uri.to_owned(),
            vec![crate::proxy::intercept::DiagRestoreEntry {
                range: (0, 0, 0, 1),
                translated_message: "orig\n译文".to_owned(),
                original_message: "orig".to_owned(),
            }],
        );

        let (tx, mut rx) = mpsc::channel(4);
        let raw_diag = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }, "message": "fresh" }]
            }
        }))
        .expect("json");
        handle_downlink_frame(&interceptor, raw_diag.clone(), &tx).await;

        assert_eq!(rx.recv().await.expect("forwarded"), raw_diag);
        assert_eq!(
            interceptor.diag_generations.get(uri).map(|g| *g),
            Some(2),
            "generation must bump even when translateDiagnostics is off"
        );
        assert!(
            !interceptor.diag_originals.contains_key(uri),
            "stale diag_originals must be evicted when new diagnostics arrive"
        );
    }
}
