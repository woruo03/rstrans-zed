//! Linux-native transparent stdio LSP proxy (`rstrans-lsp proxy -- <server> [args...]`).

pub mod intercept;

use std::ffi::OsString;
use std::io::Write as _;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rstrans_engine::TranslationEngine;
use serde_json::Value;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{
    ConfigPaths, default_cache_db_path, extract_workspace_root_from_json,
    load_validated_config_or_default,
};
use crate::proxy::intercept::{ProxyInterceptor, RpcId};
use crate::store::{CacheStoreAdapter, open_shared_cache};

const CHANNEL_CAPACITY: usize = 256;
/// Safety cap on a single LSP frame body (64 MiB) to prevent OOM on corrupt headers.
const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Safety cap on a single LSP header line (8 KiB) to prevent unbounded header buffering.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
/// Safety cap on header lines per LSP frame.
const MAX_HEADER_LINES: usize = 64;
/// Grace period for the child language server to exit after stdin EOF before `SIGKILL`.
const CHILD_EXIT_GRACE: Duration = Duration::from_millis(300);
/// Grace period to flush queued outbound frames before aborting writer tasks on shutdown.
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

/// Spawn the target language server on Linux (with `PR_SET_PDEATHSIG(SIGKILL)` orphan protection)
/// and transparently proxy LSP frames between Zed (`stdin`/`stdout`) and the child process.
///
/// Must be run on a process/thread whose lifetime matches the proxy session because Linux
/// `PR_SET_PDEATHSIG` triggers `SIGKILL` on the child when the spawning parent thread exits.
///
/// # Errors
/// Returns an error if `target` is empty, configuration/cache/engine initialization fails,
/// spawning the child language server fails, or the proxy I/O loop exits with an error.
pub async fn run_proxy(target: Vec<OsString>) -> Result<()> {
    let Some((program, args)) = target.split_first() else {
        bail!("proxy requires a target language server command after `--`");
    };

    let (cfg, runtime_cfg, source) = load_validated_config_or_default();
    tracing::info!(?source, program = ?program, "starting rstrans-lsp proxy");

    let opened = open_shared_cache(&default_cache_db_path(), runtime_cfg.cache.clone());
    let cache = opened.cache;
    let engine =
        TranslationEngine::new(runtime_cfg, Arc::new(CacheStoreAdapter::new(cache.clone())))
            .map_err(|err| anyhow::anyhow!("failed to initialize translation engine: {err}"))?;
    let paths = ConfigPaths::discover(std::env::current_dir().ok().as_deref());
    let interceptor =
        Arc::new(ProxyInterceptor::with_config_paths(engine, cfg, paths).with_cache(cache.clone()));

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    let parent_pid = std::process::id();
    #[expect(
        unsafe_code,
        reason = "Linux PR_SET_PDEATHSIG in pre_exec prevents orphan child LSP"
    )]
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "pre_exec closure inherits unsafe context for async-signal-safe orphan guards"
    )]
    // SAFETY: `pre_exec` runs between `fork` and `exec` in the child process; `prctl`,
    // `getppid`, and `_exit` are async-signal-safe on Linux and close the parent-exit race
    // window between `fork` and `prctl`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if u32::try_from(libc::getppid()).ok() != Some(parent_pid) {
                libc::_exit(1);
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

    // Give the backend LSP a brief window to exit cleanly after stdin EOF before forcing kill.
    if tokio::time::timeout(CHILD_EXIT_GRACE, child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    let _ = cache.shutdown().await;
    res
}

/// Core bidirectional LSP proxy loop decoupled from OS stdio/process handles for E2E testing.
///
/// # Errors
/// Returns an error if a proxy frame reader task panics (frame read/write errors stop the loop cleanly).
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
    let shutdown = CancellationToken::new();
    interceptor.set_shutdown_token(shutdown.clone());

    let (to_server_tx, to_server_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);
    let (to_client_tx, to_client_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAPACITY);

    let mut writer_to_server = spawn_frame_writer(server_in, to_server_rx);
    let mut writer_to_client = spawn_frame_writer(client_out, to_client_rx);

    let up_interceptor = Arc::clone(&interceptor);
    let mut uplink = tokio::spawn(async move {
        let mut reader = BufReader::new(client_in);
        let mut line_buf = Vec::with_capacity(64);
        loop {
            match read_lsp_frame_with_buf(&mut reader, &mut line_buf).await {
                Ok(Some(raw)) => {
                    let outbound = handle_uplink_frame(&up_interceptor, raw).await;
                    if to_server_tx.send(outbound).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "proxy uplink frame reader stopped");
                    break;
                }
            }
        }
    });

    let down_interceptor = Arc::clone(&interceptor);
    let mut downlink = tokio::spawn(async move {
        let mut reader = BufReader::new(server_out);
        let mut line_buf = Vec::with_capacity(64);
        loop {
            if to_client_tx.is_closed() {
                break;
            }
            match read_lsp_frame_with_buf(&mut reader, &mut line_buf).await {
                Ok(Some(raw)) => {
                    handle_downlink_frame(&down_interceptor, raw, &to_client_tx).await;
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(error = %err, "proxy downlink frame reader stopped");
                    break;
                }
            }
        }
    });

    let (winner_res, losing) = tokio::select! {
        res = &mut uplink => (res, downlink),
        res = &mut downlink => (res, uplink),
    };
    shutdown.cancel();
    interceptor.cancel_all_in_flight();
    // Abort AND await the losing task so its mpsc Sender drops immediately instead of stalling
    // writer drain for the full timeout.
    losing.abort();
    let _ = losing.await;

    // Allow writers a brief grace window to flush already-queued frames (e.g. `exit` or final response).
    drain_or_abort(&mut writer_to_server).await;
    drain_or_abort(&mut writer_to_client).await;
    winner_res.context("proxy frame reader task panicked")?;
    Ok(())
}

fn spawn_frame_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut out: W,
    mut rx: mpsc::Receiver<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(payload) = rx.recv().await {
            if write_lsp_frame(&mut out, &payload).await.is_err() {
                break;
            }
        }
        let _ = out.shutdown().await;
    })
}

async fn drain_or_abort(task: &mut tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(WRITER_DRAIN_TIMEOUT, &mut *task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}

/// Inspect an uplink (Zed -> backend LSP) frame with short-circuit zero-parse passthrough.
/// Uses slash-free suffix needles so JSON-escaped `"textDocument\/hover"` etc. are never missed.
async fn handle_uplink_frame(interceptor: &ProxyInterceptor, raw: Vec<u8>) -> Vec<u8> {
    let track_hover = interceptor.current_config().proxy.translate_hover;
    let check_init = !interceptor.initialized_seen.load(Ordering::Relaxed)
        && contains_bytes(&raw, b"\"initialize\"");
    let check_did_change_cfg = contains_bytes(&raw, b"didChangeConfiguration\"");
    let has_diag_states = !interceptor.diag_states.is_empty();
    let needs_parse = check_init
        || check_did_change_cfg
        || (track_hover && contains_bytes(&raw, b"hover\""))
        || (!interceptor.hover_cancels.is_empty() && contains_bytes(&raw, b"cancelRequest\""))
        || (has_diag_states && contains_bytes(&raw, b"codeAction\""))
        || (has_diag_states && contains_bytes(&raw, b"didClose\""));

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
            if let Some(root) = msg.get("params").and_then(extract_workspace_root_from_json) {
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
                interceptor.register_hover(id_key);
            }
            raw
        }
        "$/cancelRequest" => {
            if let Some(id_key) = msg
                .get("params")
                .and_then(|p| p.get("id"))
                .and_then(RpcId::from_json)
            {
                interceptor.cancel_hover(&id_key);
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
                interceptor.handle_did_close(uri).await;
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
    let maybe_hover = has_pending_hovers && contains_bytes(&raw, b"\"id\"");
    let maybe_diag = (cfg.proxy.translate_diagnostics || !interceptor.diag_states.is_empty())
        && contains_bytes(&raw, b"publishDiagnostics\"");

    if !maybe_diag && !maybe_hover {
        let _ = to_client.send(raw).await;
        return;
    }

    let Ok(msg) = serde_json::from_slice::<Value>(&raw) else {
        let _ = to_client.send(raw).await;
        return;
    };

    // Case 1: publishDiagnostics notification -> serialized phase-1 passthrough + phase-2 async update.
    if maybe_diag
        && msg.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
    {
        interceptor
            .handle_publish_diagnostics(raw, msg, to_client)
            .await;
        return;
    }

    // Case 2: response matching a tracked `textDocument/hover` request ID.
    // Keep the token registered while translation runs so late `$/cancelRequest` cancels it,
    // and fast-path `result: null` / error responses inline without spawning a task.
    if maybe_hover
        && msg.get("method").is_none()
        && let Some(id_key) = msg.get("id").and_then(RpcId::from_json)
        && let Some((seq, cancel)) = interceptor.hover_cancels.get(&id_key).map(|entry| {
            let (s, tok) = entry.value();
            (*s, tok.clone())
        })
    {
        if !cfg.proxy.translate_hover || msg.get("result").is_none_or(Value::is_null) {
            interceptor.remove_hover_if_seq(&id_key, seq);
            let _ = to_client.send(raw).await;
            return;
        }
        let interceptor_clone = Arc::clone(interceptor);
        let to_client = to_client.clone();
        tokio::spawn(async move {
            let outbound = interceptor_clone
                .translate_hover_response(cancel, msg)
                .await
                .and_then(|patched| serde_json::to_vec(&patched).ok())
                .unwrap_or(raw);
            interceptor_clone.remove_hover_if_seq(&id_key, seq);
            let _ = to_client.send(outbound).await;
        });
        return;
    }

    let _ = to_client.send(raw).await;
}

/// Read a single `Content-Length`-framed LSP JSON-RPC payload. Returns `Ok(None)` on clean EOF.
///
/// # Errors
/// Returns an error on unexpected EOF mid-frame, missing/duplicate/invalid `Content-Length`,
/// oversized/excessive headers, frame sizes exceeding `MAX_LSP_FRAME_BYTES`, or underlying I/O errors.
pub async fn read_lsp_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::with_capacity(64);
    read_lsp_frame_with_buf(reader, &mut line).await
}

/// Read a single `\n`-terminated line up to `max_bytes` without requiring UTF-8 validity.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize> {
    buf.clear();
    let mut total = 0_usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let (consume, found_nl) = available
            .iter()
            .position(|&b| b == b'\n')
            .map_or((available.len(), false), |pos| (pos + 1, true));
        if total + consume > max_bytes {
            bail!("LSP header line exceeds maximum allowed {max_bytes} bytes");
        }
        buf.extend_from_slice(&available[..consume]);
        total += consume;
        reader.consume(consume);
        if found_nl {
            return Ok(total);
        }
    }
}

/// Read a single LSP frame reusing a caller-owned byte header buffer (zero header alloc per frame).
async fn read_lsp_frame_with_buf<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header_line = false;
    let mut header_lines = 0_usize;

    loop {
        let n = read_bounded_line(reader, line, MAX_HEADER_LINE_BYTES).await?;
        if n == 0 {
            if saw_header_line {
                bail!("unexpected EOF while reading LSP headers");
            }
            return Ok(None);
        }

        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            bail!("too many LSP header lines (max {MAX_HEADER_LINES})");
        }

        let without_eol = line
            .strip_suffix(b"\n")
            .map_or(line.as_slice(), |s| s.strip_suffix(b"\r").unwrap_or(s));

        if without_eol.is_empty() {
            if !saw_header_line {
                continue;
            }
            break;
        }
        if without_eol.iter().all(u8::is_ascii_whitespace) {
            bail!("invalid whitespace-only LSP header separator");
        }

        saw_header_line = true;
        if let Some(colon) = without_eol.iter().position(|&b| b == b':') {
            let name = &without_eol[..colon];
            if name.eq_ignore_ascii_case(b"Content-Length") {
                if content_length.is_some() {
                    bail!("duplicate Content-Length header");
                }
                let raw_val = without_eol[colon + 1..].trim_ascii();
                if raw_val.is_empty() || !raw_val.iter().all(u8::is_ascii_digit) {
                    bail!("invalid Content-Length header");
                }
                let val_str =
                    std::str::from_utf8(raw_val).context("invalid Content-Length header")?;
                let len = val_str
                    .parse::<usize>()
                    .context("invalid Content-Length header")?;
                content_length = Some(len);
            }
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
        usize::try_from(cursor.position()).context("LSP frame header length overflow")?
    };
    writer.write_all(&header_buf[..header_len]).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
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
    use crate::config::ZedConfig;
    use crate::test_support::make_test_engine;

    fn make_default_interceptor(cfg: ZedConfig) -> ProxyInterceptor {
        ProxyInterceptor::test_with_config(cfg, None)
    }

    fn make_file_backed_interceptor(
        initial_json: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf, Arc<ProxyInterceptor>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_file = dir.path().join("rstrans.json");
        std::fs::write(&cfg_file, initial_json).expect("write");

        let paths = ConfigPaths {
            project_standalone: Some(cfg_file.clone()),
            project_zed_settings: None,
            global_zed_settings: None,
        };
        let (cfg, _) = crate::config::load_config_from_paths(&paths).expect("load");
        let interceptor = Arc::new(ProxyInterceptor::test_with_config(cfg, Some(paths)));
        (dir, cfg_file, interceptor)
    }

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

    #[tokio::test]
    async fn read_lsp_frame_validates_strict_headers_and_bounds() {
        // Missing Content-Length after another header must error immediately without desyncing.
        let missing = b"X-Other: 1\r\n\r\nContent-Length: 2\r\n\r\n{}";
        let err = read_lsp_frame(&mut BufReader::new(missing.as_slice()))
            .await
            .expect_err("missing Content-Length must error");
        assert!(err.to_string().contains("missing Content-Length"));

        // Duplicate Content-Length must be rejected.
        let dup = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
        let err = read_lsp_frame(&mut BufReader::new(dup.as_slice()))
            .await
            .expect_err("duplicate Content-Length must error");
        assert!(err.to_string().contains("duplicate Content-Length"));

        // Signed "+10" must be rejected.
        let signed = b"Content-Length: +10\r\n\r\n0123456789";
        let err = read_lsp_frame(&mut BufReader::new(signed.as_slice()))
            .await
            .expect_err("signed Content-Length must error");
        assert!(err.to_string().contains("invalid Content-Length"));

        // Whitespace-only separator must be rejected.
        let ws_sep = b"Content-Length: 2\r\n   \r\n{}";
        let err = read_lsp_frame(&mut BufReader::new(ws_sep.as_slice()))
            .await
            .expect_err("whitespace-only separator must error");
        assert!(err.to_string().contains("whitespace-only"));

        // LF-only headers and leading blank line are accepted.
        let lf_only = b"\nContent-Length: 2\n\n{}";
        let frame = read_lsp_frame(&mut BufReader::new(lf_only.as_slice()))
            .await
            .expect("lf read")
            .expect("some frame");
        assert_eq!(frame, b"{}");

        // Non-UTF-8 bytes in unrecognized headers are tolerated.
        let non_utf8 = b"X-Bin: \xff\xfe\r\nContent-Length: 2\r\n\r\n{}";
        let frame = read_lsp_frame(&mut BufReader::new(non_utf8.as_slice()))
            .await
            .expect("non-utf8 header tolerated")
            .expect("some frame");
        assert_eq!(frame, b"{}");

        // Oversized header line (> 8 KiB) is rejected.
        let mut huge_header = vec![b'X'; MAX_HEADER_LINE_BYTES + 16];
        huge_header.extend_from_slice(b": 1\r\n\r\n");
        let err = read_lsp_frame(&mut BufReader::new(huge_header.as_slice()))
            .await
            .expect_err("oversized header line must error");
        assert!(err.to_string().contains("header line exceeds maximum"));

        // Excessive header lines (> 64) are rejected.
        let mut many_headers = Vec::new();
        for _ in 0..=MAX_HEADER_LINES {
            many_headers.extend_from_slice(b"X-A: 1\r\n");
        }
        many_headers.extend_from_slice(b"Content-Length: 2\r\n\r\n{}");
        let err = read_lsp_frame(&mut BufReader::new(many_headers.as_slice()))
            .await
            .expect_err("too many header lines must error");
        assert!(err.to_string().contains("too many LSP header lines"));
    }

    #[tokio::test]
    async fn uplink_and_downlink_match_json_escaped_slash_methods() {
        let cfg = ZedConfig::default();
        let interceptor = Arc::new(make_default_interceptor(cfg));

        // JSON-escaped `textDocument\/hover` must still register hover tracking.
        let escaped_hover =
            br#"{"jsonrpc":"2.0","id":12,"method":"textDocument\/hover","params":{}}"#;
        let _ = handle_uplink_frame(&interceptor, escaped_hover.to_vec()).await;
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(12)));

        // JSON-escaped `$\/cancelRequest` must cancel and remove it.
        let escaped_cancel = br#"{"jsonrpc":"2.0","method":"$\/cancelRequest","params":{"id":12}}"#;
        let _ = handle_uplink_frame(&interceptor, escaped_cancel.to_vec()).await;
        assert!(interceptor.hover_cancels.is_empty());

        // JSON-escaped `textDocument\/publishDiagnostics` must trigger generation bump.
        let (tx, mut rx) = mpsc::channel(4);
        let escaped_diag = br#"{"jsonrpc":"2.0","method":"textDocument\/publishDiagnostics","params":{"uri":"file:///tmp/esc.rs","diagnostics":[]}}"#.to_vec();
        handle_downlink_frame(&interceptor, escaped_diag.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("forwarded"), escaped_diag);
        assert!(interceptor.diag_states.contains_key("file:///tmp/esc.rs"));
    }

    #[tokio::test]
    async fn uplink_tracks_and_cancels_hover_without_leaking_when_disabled() {
        let mut cfg = ZedConfig::default();
        cfg.proxy.translate_hover = false;
        let interceptor = make_default_interceptor(cfg);

        let hover_raw =
            br#"{"jsonrpc":"2.0","id":9,"method":"textDocument/hover","params":{}}"#.to_vec();
        assert_eq!(
            handle_uplink_frame(&interceptor, hover_raw.clone()).await,
            hover_raw
        );
        assert!(interceptor.hover_cancels.is_empty());

        // When enabled, hover inserts a token and $/cancelRequest cancels & removes it.
        let enabled_interceptor = make_default_interceptor(ZedConfig::default());
        handle_uplink_frame(&enabled_interceptor, hover_raw).await;
        let token = enabled_interceptor
            .hover_cancels
            .get(&RpcId::Num(9))
            .expect("tracked")
            .value()
            .1
            .clone();
        assert!(!token.is_cancelled());

        let cancel_raw =
            br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":9}}"#.to_vec();
        handle_uplink_frame(&enabled_interceptor, cancel_raw).await;
        assert!(token.is_cancelled());
        assert!(enabled_interceptor.hover_cancels.is_empty());

        // didClose cleans up diagnostic state and cancels token for the closed URI.
        let diag_token = CancellationToken::new();
        enabled_interceptor.diag_states.insert(
            "file:///tmp/closed.rs".to_owned(),
            crate::proxy::intercept::DiagUriState {
                generation: 3,
                seq: 1,
                cancel: diag_token.clone(),
                originals: Vec::new(),
            },
        );
        let close_raw = br#"{"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":"file:///tmp/closed.rs"}}}"#.to_vec();
        handle_uplink_frame(&enabled_interceptor, close_raw).await;
        assert!(diag_token.is_cancelled());
        assert!(enabled_interceptor.diag_states.is_empty());
    }

    #[tokio::test]
    async fn downlink_null_hover_fast_path_cleans_tracking_without_spawning() {
        let interceptor = Arc::new(make_default_interceptor(ZedConfig::default()));

        let hover_req =
            br#"{"jsonrpc":"2.0","id":77,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req).await;
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(77)));

        let (tx, mut rx) = mpsc::channel(4);
        let null_resp = br#"{"jsonrpc":"2.0","id":77,"result":null}"#.to_vec();
        handle_downlink_frame(&interceptor, null_resp.clone(), &tx).await;
        assert!(interceptor.hover_cancels.is_empty());
        assert_eq!(rx.recv().await.expect("frame"), null_resp);
    }

    #[tokio::test]
    async fn late_cancel_request_cancels_in_flight_hover_translation_and_forwards_original() {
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

        let (mut cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        cfg.proxy.hover_timeout_ms = 2_000;
        let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));

        let hover_req =
            br#"{"jsonrpc":"2.0","id":99,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req).await;
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(99)));

        let (tx, mut rx) = mpsc::channel(4);
        let hover_resp = br#"{"jsonrpc":"2.0","id":99,"result":{"contents":{"kind":"markdown","value":"Original doc."}}}"#.to_vec();
        handle_downlink_frame(&interceptor, hover_resp, &tx).await;

        tokio::time::sleep(Duration::from_millis(30)).await;
        let cancel_notif =
            br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":99}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, cancel_notif).await;

        let out = tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("cancelled hover must return promptly")
            .expect("payload");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Original doc."));
        assert!(!text.contains("不应返回此译文"));
        assert!(interceptor.hover_cancels.is_empty());
    }

    #[tokio::test]
    async fn uplink_initialize_discovers_project_config_and_did_change_config_reloads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zed_dir = dir.path().join(".zed");
        std::fs::create_dir_all(&zed_dir).expect("mkdir");
        let standalone = zed_dir.join("rstrans.json");
        std::fs::write(
            &standalone,
            r#"{ "proxy": { "hoverContentMode": "prependAbove" } }"#,
        )
        .expect("write");

        let interceptor = make_default_interceptor(ZedConfig::default());

        let init_req = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{ "uri": format!("file://{}", dir.path().display()), "name": "proj" }]
            }
        }))
        .expect("init json");
        let _ = handle_uplink_frame(&interceptor, init_req).await;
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
        let _ = handle_uplink_frame(&interceptor, cfg_notif).await;
        assert_eq!(
            interceptor.current_config().proxy.hover_content_mode,
            rstrans_protocol::config::HoverDisplayMode::Replace
        );
    }

    #[tokio::test]
    async fn read_lsp_frame_handles_zero_length_and_rejects_truncated_header_or_body() {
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

        let mut mid_header = BufReader::new(&b"Content-Length: 12\r\n"[..]);
        let err = read_lsp_frame(&mut mid_header)
            .await
            .expect_err("mid-header EOF must error");
        assert!(
            err.to_string()
                .contains("unexpected EOF while reading LSP headers")
        );

        let mut short_body = BufReader::new(&b"Content-Length: 20\r\n\r\n{\"jsonrpc\":2}"[..]);
        assert!(
            read_lsp_frame(&mut short_body).await.is_err(),
            "truncated body must error"
        );
    }

    #[tokio::test]
    async fn downlink_evicts_hover_cancel_token_when_translate_hover_toggled_off_mid_flight() {
        let (_dir, cfg_file, interceptor) =
            make_file_backed_interceptor(r#"{ "proxy": { "translateHover": true } }"#);

        let hover_req =
            br#"{"jsonrpc":"2.0","id":55,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req).await;
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(55)));

        std::fs::write(&cfg_file, r#"{ "proxy": { "translateHover": false } }"#).expect("write");
        assert!(interceptor.reload_config());
        assert!(!interceptor.current_config().proxy.translate_hover);

        let (tx, mut rx) = mpsc::channel(4);
        let raw_resp = br#"{"jsonrpc":"2.0","id":55,"result":{"contents":{"kind":"markdown","value":"Raw doc."}}}"#.to_vec();
        handle_downlink_frame(&interceptor, raw_resp.clone(), &tx).await;

        assert!(
            interceptor.hover_cancels.is_empty(),
            "hover_cancels entry must be evicted even when translate_hover was toggled off"
        );
        assert_eq!(rx.recv().await.expect("forwarded"), raw_resp);
    }

    #[tokio::test]
    async fn uplink_cancel_request_still_cancels_in_flight_hover_after_translate_hover_toggled_off()
    {
        let (_dir, cfg_file, interceptor) =
            make_file_backed_interceptor(r#"{ "proxy": { "translateHover": true } }"#);

        let hover_req =
            br#"{"jsonrpc":"2.0","id":88,"method":"textDocument/hover","params":{}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, hover_req).await;
        let token = interceptor
            .hover_cancels
            .get(&RpcId::Num(88))
            .expect("tracked")
            .value()
            .1
            .clone();

        std::fs::write(&cfg_file, r#"{ "proxy": { "translateHover": false } }"#).expect("write");
        assert!(interceptor.reload_config());

        let cancel_notif =
            br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":88}}"#.to_vec();
        let _ = handle_uplink_frame(&interceptor, cancel_notif).await;
        assert!(
            token.is_cancelled(),
            "in-flight hover token must still be cancelled after translateHover toggled off"
        );
        assert!(interceptor.hover_cancels.is_empty());
    }

    #[tokio::test]
    async fn downlink_clears_stale_diagnostics_and_bumps_generation_after_translate_diagnostics_toggled_off()
     {
        let (_dir, _cfg_file, interceptor) =
            make_file_backed_interceptor(r#"{ "proxy": { "translateDiagnostics": false } }"#);

        let uri = "file:///tmp/toggled_off.rs";
        let old_cancel = CancellationToken::new();
        interceptor.diag_states.insert(
            uri.to_owned(),
            crate::proxy::intercept::DiagUriState {
                generation: 1,
                seq: 1,
                cancel: old_cancel.clone(),
                originals: vec![crate::proxy::intercept::DiagRestoreEntry {
                    range: (0, 0, 0, 1),
                    translated_message: "orig\n译文".to_owned(),
                    original_message: "orig".to_owned(),
                }],
            },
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
        assert!(old_cancel.is_cancelled());
        let state = interceptor.diag_states.get(uri).expect("state retained");
        assert_eq!(
            state.generation, 2,
            "generation must bump even when translateDiagnostics is off"
        );
        assert!(
            state.originals.is_empty(),
            "stale originals must be cleared when new diagnostics arrive"
        );
        drop(state);

        // An untracked URI arriving while translateDiagnostics is off must NOT allocate a dead entry.
        let untracked_uri = "file:///tmp/untracked_while_off.rs";
        let untracked_diag = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": untracked_uri,
                "diagnostics": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }, "message": "ignored" }]
            }
        }))
        .expect("json");
        handle_downlink_frame(&interceptor, untracked_diag.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("forwarded"), untracked_diag);
        assert!(
            interceptor.diag_states.get(untracked_uri).is_none(),
            "untracked URI must not be inserted into diag_states when translateDiagnostics is off"
        );
    }

    #[tokio::test]
    async fn run_proxy_io_shuts_down_quickly_and_cancels_in_flight_tasks() {
        let interceptor = Arc::new(make_default_interceptor(ZedConfig::default()));
        let (client_in_w, client_in_r) = tokio::io::duplex(4096);
        let (client_out_w, _client_out_r) = tokio::io::duplex(4096);
        let (server_in_w, _server_in_r) = tokio::io::duplex(4096);
        let (server_out_w, server_out_r) = tokio::io::duplex(4096);

        interceptor.register_hover(RpcId::Num(1));
        let tracked_tok = interceptor
            .hover_cancels
            .get(&RpcId::Num(1))
            .expect("tracked")
            .value()
            .1
            .clone();

        let task = tokio::spawn(run_proxy_io(
            client_in_r,
            client_out_w,
            server_in_w,
            server_out_r,
            Arc::clone(&interceptor),
        ));

        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(client_in_w);
        drop(server_out_w);

        let res = tokio::time::timeout(Duration::from_millis(150), task)
            .await
            .expect("run_proxy_io must shut down promptly without stalling")
            .expect("join ok");
        assert!(res.is_ok());
        assert!(tracked_tok.is_cancelled());
        assert!(interceptor.hover_cancels.is_empty());
        assert!(interceptor.diag_states.is_empty());
    }

    #[tokio::test]
    async fn downlink_diagnostics_phase1_and_phase2_serialize_under_commit_lock() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "content": "[\"未使用的变量\"]" } }]
            })))
            .mount(&mock)
            .await;

        let (cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));
        let (tx, mut rx) = mpsc::channel(8);
        let uri = "file:///tmp/diag_race_clear.rs";

        // Gen-1 publish with diagnostics.
        let gen1 = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
                    "message": "unused variable"
                }]
            }
        }))
        .expect("gen1");
        let gen2 = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri, "diagnostics": [] }
        }))
        .expect("gen2");

        // Hold diag_commit_lock after starting gen-1 so gen-1's translation finishes while
        // gen-2 waits to enter commit lock.
        handle_downlink_frame(&interceptor, gen1, &tx).await;
        let guard = interceptor.diag_commit_lock.lock().await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let i_clone = Arc::clone(&interceptor);
        let tx_clone = tx.clone();
        let gen2_task = tokio::spawn(async move {
            handle_downlink_frame(&i_clone, gen2, &tx_clone).await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(guard);
        gen2_task.await.expect("gen2 join");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let val: Value = serde_json::from_slice(&frame).expect("json frame");
            frames.push(val);
        }
        let last = frames.last().expect("at least one frame");
        assert_eq!(
            last["params"]["diagnostics"].as_array().map(Vec::len),
            Some(0),
            "last frame must be empty gen-2 clear, got: {frames:?}"
        );
        let state = interceptor.diag_states.get(uri).expect("state exists");
        assert!(
            state.originals.is_empty(),
            "stale gen-1 originals must not remain after gen-2 clear"
        );
    }

    #[tokio::test]
    async fn uplink_did_close_serializes_with_diag_commit_lock_and_blocks_stale_phase2() {
        use tokio::sync::Notify;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct NotifyThenRespond {
            seen: Arc<Notify>,
            delay: Duration,
            body: Value,
        }

        impl Respond for NotifyThenRespond {
            fn respond(&self, _request: &Request) -> ResponseTemplate {
                self.seen.notify_one();
                ResponseTemplate::new(200)
                    .set_delay(self.delay)
                    .set_body_json(self.body.clone())
            }
        }

        let req_seen = Arc::new(Notify::new());
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(NotifyThenRespond {
                seen: Arc::clone(&req_seen),
                delay: Duration::from_millis(80),
                body: serde_json::json!({
                    "choices": [{ "message": { "content": "[\"已关闭文件诊断\"]" } }]
                }),
            })
            .mount(&mock)
            .await;

        let (cfg, engine) = make_test_engine(format!("{}/v1", mock.uri()));
        let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));
        let (tx, mut rx) = mpsc::channel(8);
        let uri = "file:///tmp/diag_race_close.rs";

        let gen1 = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
                    "message": "stale diag"
                }]
            }
        }))
        .expect("gen1");
        let close = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": uri } }
        }))
        .expect("didClose");

        handle_downlink_frame(&interceptor, gen1, &tx).await;
        // Acquire diag_commit_lock immediately and queue didClose FIRST on the FIFO mutex
        // before the mock finishes responding so translate_batch completes cleanly while
        // gen-1 queues behind didClose on diag_commit_lock.
        let guard = interceptor.diag_commit_lock.lock().await;
        let phase1: Value =
            serde_json::from_slice(&rx.recv().await.expect("phase1")).expect("json");
        assert_eq!(phase1["params"]["diagnostics"][0]["message"], "stale diag");

        let close_started = Arc::new(Notify::new());
        let close_started_tx = Arc::clone(&close_started);
        let i_clone = Arc::clone(&interceptor);
        let close_task = tokio::spawn(async move {
            close_started_tx.notify_one();
            let _ = handle_uplink_frame(&i_clone, close).await;
        });
        close_started.notified().await;
        tokio::task::yield_now().await;
        req_seen.notified().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        drop(guard);
        close_task.await.expect("close join");

        assert!(
            interceptor.diag_states.get(uri).is_none(),
            "didClose must remove URI state"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(80), rx.recv())
                .await
                .is_err(),
            "stale phase-2 must be dropped after didClose wins diag_commit_lock"
        );
        assert_eq!(
            mock.received_requests().await.expect("reqs").len(),
            1,
            "translate_batch must have completed against upstream before didClose cancelled"
        );
    }

    #[tokio::test]
    async fn run_proxy_rejects_empty_target_and_drain_flushes_queued_frames() {
        let err = run_proxy(Vec::new())
            .await
            .expect_err("empty proxy target must fail");
        assert!(
            err.to_string().contains("proxy requires a target"),
            "unexpected error: {err}"
        );

        let interceptor = Arc::new(make_default_interceptor(ZedConfig::default()));
        let (mut client_in_w, client_in_r) = tokio::io::duplex(4096);
        let (client_out_w, _client_out_r) = tokio::io::duplex(4096);
        let (server_in_w, server_in_r) = tokio::io::duplex(4096);
        let (_server_out_w, server_out_r) = tokio::io::duplex(4096);

        let task = tokio::spawn(run_proxy_io(
            client_in_r,
            client_out_w,
            server_in_w,
            server_out_r,
            interceptor,
        ));

        let exit_notif = br#"{"jsonrpc":"2.0","method":"exit","params":null}"#;
        write_lsp_frame(&mut client_in_w, exit_notif)
            .await
            .expect("write exit");
        drop(client_in_w);

        let mut srv_reader = BufReader::new(server_in_r);
        let flushed = read_lsp_frame(&mut srv_reader)
            .await
            .expect("read flushed frame")
            .expect("exit frame must be flushed before writer abort");
        assert_eq!(flushed, exit_notif);

        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("proxy exits cleanly")
            .expect("join ok")
            .expect("run_proxy_io ok");
    }

    struct ChunkedReader<'a> {
        data: &'a [u8],
        chunk_size: usize,
    }

    impl tokio::io::AsyncRead for ChunkedReader<'_> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.data.is_empty() {
                return std::task::Poll::Ready(Ok(()));
            }
            let take = self.data.len().min(self.chunk_size).min(buf.remaining());
            buf.put_slice(&self.data[..take]);
            self.data = &self.data[take..];
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn read_lsp_frame_handles_chunked_single_byte_reads_and_multiframe_utf8_roundtrip() {
        let p1 = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
        let p2 = "{\"jsonrpc\":\"2.0\",\"msg\":\"中文多字节负载🚀\"}".as_bytes();
        let p3 = br#"{"jsonrpc":"2.0","method":"exit"}"#;

        let mut wire = Vec::new();
        // Frame 1: mixed-case header + tabs + extra header.
        wire.extend_from_slice(
            format!("X-Trace: 1\r\ncOnTeNt-LeNgTh:\t {} \t\r\n\r\n", p1.len()).as_bytes(),
        );
        wire.extend_from_slice(p1);
        // Frames 2 and 3 written via write_lsp_frame.
        write_lsp_frame(&mut wire, p2).await.expect("write p2");
        write_lsp_frame(&mut wire, p3).await.expect("write p3");

        let mut reader = BufReader::with_capacity(
            4,
            ChunkedReader {
                data: &wire,
                chunk_size: 1,
            },
        );
        assert_eq!(
            read_lsp_frame(&mut reader)
                .await
                .expect("f1")
                .expect("some"),
            p1
        );
        assert_eq!(
            read_lsp_frame(&mut reader)
                .await
                .expect("f2")
                .expect("some"),
            p2
        );
        assert_eq!(
            read_lsp_frame(&mut reader)
                .await
                .expect("f3")
                .expect("some"),
            p3
        );
        assert!(read_lsp_frame(&mut reader).await.expect("eof").is_none());
    }

    #[tokio::test]
    async fn read_lsp_frame_rejects_negative_empty_overflow_and_enforces_exact_header_bounds() {
        for bad in [
            &b"Content-Length: -5\r\n\r\n"[..],
            &b"Content-Length:   \r\n\r\n"[..],
            &b"Content-Length: 99999999999999999999999999999\r\n\r\n"[..],
        ] {
            let err = read_lsp_frame(&mut BufReader::new(bad))
                .await
                .expect_err("invalid Content-Length must error");
            assert!(
                err.to_string().contains("invalid Content-Length"),
                "unexpected err for {bad:?}: {err}"
            );
        }

        // Exact MAX_HEADER_LINES (62 extra + Content-Length + empty separator = 64) succeeds.
        let mut exact_headers = Vec::new();
        for _ in 0..(MAX_HEADER_LINES - 2) {
            exact_headers.extend_from_slice(b"X-H: 1\r\n");
        }
        exact_headers.extend_from_slice(b"Content-Length: 2\r\n\r\n{}");
        let ok_frame = read_lsp_frame(&mut BufReader::new(exact_headers.as_slice()))
            .await
            .expect("exact 64 header lines must succeed")
            .expect("some frame");
        assert_eq!(ok_frame, b"{}");

        // Exact MAX_HEADER_LINE_BYTES header line (including `\r\n`) succeeds; +1 byte fails.
        let exact_val_len = MAX_HEADER_LINE_BYTES - b"X-Pad: ".len() - b"\r\n".len();
        let mut exact_line = b"X-Pad: ".to_vec();
        exact_line.extend(std::iter::repeat_n(b'a', exact_val_len));
        exact_line.extend_from_slice(b"\r\nContent-Length: 2\r\n\r\n{}");
        let ok_line = read_lsp_frame(&mut BufReader::new(exact_line.as_slice()))
            .await
            .expect("exact max header line must succeed")
            .expect("some frame");
        assert_eq!(ok_line, b"{}");

        let mut over_line = b"X-Pad: ".to_vec();
        over_line.extend(std::iter::repeat_n(b'a', exact_val_len + 1));
        over_line.extend_from_slice(b"\r\nContent-Length: 2\r\n\r\n{}");
        assert!(
            read_lsp_frame(&mut BufReader::new(over_line.as_slice()))
                .await
                .is_err(),
            "header line exceeding MAX_HEADER_LINE_BYTES by 1 must fail"
        );
    }

    #[tokio::test]
    async fn non_utf8_and_invalid_json_frames_pass_through_unchanged() {
        let non_utf8_body = b"\xff\xfe\"textDocument/hover\"publishDiagnostics\"id\"";
        let mut wire = Vec::new();
        write_lsp_frame(&mut wire, non_utf8_body)
            .await
            .expect("write");
        let decoded = read_lsp_frame(&mut BufReader::new(wire.as_slice()))
            .await
            .expect("read non-utf8 payload")
            .expect("some");
        assert_eq!(decoded, non_utf8_body);

        let interceptor = Arc::new(make_default_interceptor(ZedConfig::default()));
        interceptor.register_hover(RpcId::Num(1));

        // Invalid JSON matching uplink needles passes through untouched.
        let bad_uplink = br#"{"method":"textDocument/hover", broken"#.to_vec();
        assert_eq!(
            handle_uplink_frame(&interceptor, bad_uplink.clone()).await,
            bad_uplink
        );
        assert_eq!(
            handle_uplink_frame(&interceptor, non_utf8_body.to_vec()).await,
            non_utf8_body
        );

        // Invalid JSON and non-UTF-8 frames matching downlink needles pass through untouched.
        let (tx, mut rx) = mpsc::channel(4);
        let bad_downlink =
            br#"{"method":"textDocument/publishDiagnostics","id":1, broken"#.to_vec();
        handle_downlink_frame(&interceptor, bad_downlink.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("bad downlink"), bad_downlink);

        handle_downlink_frame(&interceptor, non_utf8_body.to_vec(), &tx).await;
        assert_eq!(rx.recv().await.expect("non-utf8 downlink"), non_utf8_body);
    }

    #[test]
    fn contains_bytes_handles_edge_cases() {
        assert!(!contains_bytes(b"hello", b""));
        assert!(!contains_bytes(b"hi", b"hello"));
        assert!(contains_bytes(b"hello", b"hello"));
        assert!(contains_bytes(b"hello", b"he"));
        assert!(contains_bytes(b"hello", b"lo"));
        assert!(contains_bytes(b"aaab", b"aab"));
        assert!(!contains_bytes(b"aaac", b"aab"));
    }

    #[tokio::test]
    async fn uplink_initialize_root_variants_percent_encoded_non_file_and_once_guard() {
        use rstrans_protocol::config::HoverDisplayMode;

        let base = tempfile::tempdir().expect("tempdir");
        let spaced = base.path().join("my workspace");
        std::fs::create_dir_all(spaced.join(".zed")).expect("mkdir spaced");
        std::fs::write(
            spaced.join(".zed").join("rstrans.json"),
            r#"{ "proxy": { "hoverContentMode": "replace" } }"#,
        )
        .expect("write spaced");

        let other = base.path().join("other");
        std::fs::create_dir_all(other.join(".zed")).expect("mkdir other");
        std::fs::write(
            other.join(".zed").join("rstrans.json"),
            r#"{ "proxy": { "hoverContentMode": "appendBelow" } }"#,
        )
        .expect("write other");

        let encoded_spaced_uri = format!(
            "file://{}",
            spaced.display().to_string().replace(' ', "%20")
        );

        // 1. workspaceFolders skips non-file URI and decodes percent-encoded space; second initialize ignored.
        let i_folders = make_default_interceptor(ZedConfig::default());
        let init1 = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "workspaceFolders": [
                    { "uri": "untitled://scratch", "name": "scratch" },
                    { "uri": encoded_spaced_uri, "name": "spaced" }
                ]
            }
        }))
        .expect("json");
        let _ = handle_uplink_frame(&i_folders, init1).await;
        assert_eq!(
            i_folders.current_config().proxy.hover_content_mode,
            HoverDisplayMode::Replace
        );
        let init2 = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "initialize",
            "params": { "rootUri": format!("file://{}", other.display()) }
        }))
        .expect("json");
        let _ = handle_uplink_frame(&i_folders, init2).await;
        assert_eq!(
            i_folders.current_config().proxy.hover_content_mode,
            HoverDisplayMode::Replace,
            "second initialize must be ignored once initialized_seen is set"
        );

        // 2. rootUri fallback with percent-encoded space.
        let i_root_uri = make_default_interceptor(ZedConfig::default());
        let init_uri = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "rootUri": encoded_spaced_uri }
        }))
        .expect("json");
        let _ = handle_uplink_frame(&i_root_uri, init_uri).await;
        assert_eq!(
            i_root_uri.current_config().proxy.hover_content_mode,
            HoverDisplayMode::Replace
        );

        // 3. rootPath fallback when rootUri is non-file.
        let i_root_path = make_default_interceptor(ZedConfig::default());
        let init_path = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "rootUri": "https://example.com/ws",
                "rootPath": other.display().to_string()
            }
        }))
        .expect("json");
        let _ = handle_uplink_frame(&i_root_path, init_path).await;
        assert_eq!(
            i_root_path.current_config().proxy.hover_content_mode,
            HoverDisplayMode::AppendBelow
        );

        // 4. Non-file URI with no rootPath leaves defaults intact.
        let i_non_file = make_default_interceptor(ZedConfig::default());
        let init_non_file = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "rootUri": "https://example.com/ws" }
        }))
        .expect("json");
        let _ = handle_uplink_frame(&i_non_file, init_non_file).await;
        assert_eq!(
            i_non_file.current_config().proxy.hover_content_mode,
            ZedConfig::default().proxy.hover_content_mode
        );
    }

    #[tokio::test]
    async fn downlink_error_response_string_id_and_server_request_id_collision() {
        let interceptor = Arc::new(make_default_interceptor(ZedConfig::default()));
        interceptor.register_hover(RpcId::Num(77));
        interceptor.register_hover(RpcId::Num(88));
        interceptor.register_hover(RpcId::Str("str-hover".to_owned()));

        let (tx, mut rx) = mpsc::channel(8);

        // 1. Hover error response cleans up tracking and forwards unchanged.
        let err_resp =
            br#"{"jsonrpc":"2.0","id":77,"error":{"code":-32603,"message":"internal error"}}"#
                .to_vec();
        handle_downlink_frame(&interceptor, err_resp.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("err"), err_resp);
        assert!(!interceptor.hover_cancels.contains_key(&RpcId::Num(77)));

        // 2. Server-initiated request with colliding ID 88 MUST NOT evict pending hover 88.
        let srv_req =
            br#"{"jsonrpc":"2.0","id":88,"method":"window/showMessageRequest","params":{}}"#
                .to_vec();
        handle_downlink_frame(&interceptor, srv_req.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("srv_req"), srv_req);
        assert!(
            interceptor.hover_cancels.contains_key(&RpcId::Num(88)),
            "server-to-client request sharing numeric ID must not evict pending hover"
        );

        // 3. Unrelated response ID passes through without touching remaining hovers.
        let other_resp = br#"{"jsonrpc":"2.0","id":999,"result":[]}"#.to_vec();
        handle_downlink_frame(&interceptor, other_resp.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("other"), other_resp);
        assert!(interceptor.hover_cancels.contains_key(&RpcId::Num(88)));

        // 4. String RpcId null hover response cleans up cleanly.
        let str_null = br#"{"jsonrpc":"2.0","id":"str-hover","result":null}"#.to_vec();
        handle_downlink_frame(&interceptor, str_null.clone(), &tx).await;
        assert_eq!(rx.recv().await.expect("str_null"), str_null);
        assert!(
            !interceptor
                .hover_cancels
                .contains_key(&RpcId::Str("str-hover".to_owned()))
        );
    }

    #[tokio::test]
    async fn uplink_code_action_rewrites_matching_and_passes_unmatched_unchanged() {
        let interceptor = make_default_interceptor(ZedConfig::default());
        let uri = "file:///tmp/uplink_ca.rs";
        interceptor.diag_states.insert(
            uri.to_owned(),
            crate::proxy::intercept::DiagUriState {
                generation: 1,
                seq: 1,
                cancel: CancellationToken::new(),
                originals: vec![crate::proxy::intercept::DiagRestoreEntry {
                    range: (1, 0, 1, 4),
                    translated_message: "missing semicolon\n缺少分号".to_owned(),
                    original_message: "missing semicolon".to_owned(),
                }],
            },
        );

        let matching = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": 5, "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "context": {
                    "diagnostics": [{
                        "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 4 } },
                        "message": "missing semicolon\n缺少分号"
                    }]
                }
            }
        }))
        .expect("json");
        let patched_bytes = handle_uplink_frame(&interceptor, matching).await;
        let patched: Value = serde_json::from_slice(&patched_bytes).expect("parsed");
        assert_eq!(
            patched["params"]["context"]["diagnostics"][0]["message"],
            "missing semicolon"
        );

        let unmatched = br#"{"jsonrpc":"2.0","id":6,"method":"textDocument/codeAction","params":{"textDocument":{"uri":"file:///tmp/uplink_ca.rs"},"context":{"diagnostics":[{"message":"other"}]}}}"#.to_vec();
        assert_eq!(
            handle_uplink_frame(&interceptor, unmatched.clone()).await,
            unmatched
        );
    }

    #[tokio::test]
    async fn run_proxy_nonexistent_program_errors_and_run_proxy_io_stops_on_server_early_eof() {
        let err = run_proxy(vec![OsString::from(
            "/nonexistent-rstrans-proxy-target-binary",
        )])
        .await
        .expect_err("nonexistent binary must fail to spawn");
        assert!(
            err.to_string().contains("failed to spawn target LSP"),
            "unexpected error: {err}"
        );

        // Backend closes stdout early while client stdin remains open -> clean prompt exit.
        let interceptor = Arc::new(make_default_interceptor(ZedConfig::default()));
        let (_client_in_w, client_in_r) = tokio::io::duplex(4096);
        let (client_out_w, _client_out_r) = tokio::io::duplex(4096);
        let (server_in_w, _server_in_r) = tokio::io::duplex(4096);
        let (server_out_w, server_out_r) = tokio::io::duplex(4096);

        interceptor.register_hover(RpcId::Num(42));
        let hover_tok = interceptor
            .hover_cancels
            .get(&RpcId::Num(42))
            .expect("tracked")
            .value()
            .1
            .clone();

        let task = tokio::spawn(run_proxy_io(
            client_in_r,
            client_out_w,
            server_in_w,
            server_out_r,
            Arc::clone(&interceptor),
        ));

        drop(server_out_w);

        tokio::time::timeout(Duration::from_millis(250), task)
            .await
            .expect("run_proxy_io must terminate promptly on backend EOF")
            .expect("join ok")
            .expect("run_proxy_io ok");
        assert!(hover_tok.is_cancelled());
        assert!(
            interceptor.hover_cancels.is_empty(),
            "hover_cancels must be cleared on backend EOF"
        );
    }
}
