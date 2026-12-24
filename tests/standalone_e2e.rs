//! End-to-end tests for standalone `rstrans-lsp` over real LSP frames.

mod common;
#[path = "common/lsp_client.rs"]
mod lsp_client;

use std::sync::Arc;
use std::time::Duration;

use lsp_server::Message;
use lsp_types::{
    CodeLens, CodeLensParams, ExecuteCommandParams, HoverParams, InlayHint, InlayHintLabel,
    InlayHintParams, Position, Range, TextDocumentContentChangeEvent, TextDocumentIdentifier,
    TextDocumentPositionParams, Uri,
};
use rstrans_cache::CacheBackend;
use rstrans_lsp::config::{BrowseMode, ZedConfig};
use rstrans_lsp::features::code_lens::SHOW_TRANSLATION_COMMAND;
use rstrans_lsp::server::{
    CACHE_STATS_COMMAND, CLEAR_CACHE_COMMAND, RELOAD_CONFIG_COMMAND, ServerState,
};
use serde_json::{Value, json};
use wiremock::MockServer;

use common::{mock_openai_config, mount_openai_translation};
use lsp_client::TestLspClient;

fn code_lens_params(uri: &Uri) -> Value {
    serde_json::to_value(CodeLensParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        partial_result_params: lsp_types::PartialResultParams::default(),
    })
    .expect("codeLens params")
}

#[test]
fn standalone_lsp_e2e_hover_inlay_hint_and_code_lens() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "初始化连接池", 0).await;
        srv
    });

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);

    let init_resp = client.initialize(json!({ "capabilities": {} }));
    assert!(init_resp.error.is_none(), "initialize must succeed");

    let uri: Uri = "file:///tmp/pool.rs".parse().expect("uri");
    client.open_rust(&uri, "// Initialize pool\nfn init_pool() {}\n");
    client.change_doc(
        &uri,
        2,
        vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(0, 14), Position::new(0, 18))),
            range_length: None,
            text: "connection pool".to_owned(),
        }],
    );

    // Hover on comment -> translated.
    let hover_resp = client.request(
        "textDocument/hover",
        serde_json::to_value(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, 5),
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("hover params"),
    );
    let hover_val = hover_resp.result.expect("hover result")["contents"]["value"]
        .as_str()
        .expect("hover md")
        .to_owned();
    assert!(hover_val.contains("初始化连接池"), "hover got: {hover_val}");

    // Hover on code symbol (`init_pool`) -> null (must not obstruct rust-analyzer).
    let sym_resp = client.request(
        "textDocument/hover",
        serde_json::to_value(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(1, 5),
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("symbol hover"),
    );
    assert_eq!(
        sym_resp.result,
        Some(Value::Null),
        "code hover must be null"
    );

    // InlayHint returns populated hints directly (no resolve step).
    let ih_resp = client.request(
        "textDocument/inlayHint",
        serde_json::to_value(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(2, 0)),
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("inlayHint params"),
    );
    let hints: Vec<InlayHint> =
        serde_json::from_value(ih_resp.result.expect("hints")).expect("parse hints");
    assert_eq!(hints.len(), 1, "expected one inlay hint");
    assert!(
        hints[0].text_edits.is_none(),
        "inlay hint must be read-only"
    );
    match &hints[0].label {
        InlayHintLabel::String(s) => assert_eq!(s, "初始化连接池"),
        InlayHintLabel::LabelParts(_) => panic!("expected string inlay hint label"),
    }

    verify_code_lens_resolve_and_exec(&mut client, &uri);
    client.shutdown();
}

fn verify_code_lens_resolve_and_exec(client: &mut TestLspClient, uri: &Uri) {
    // CodeLens returns populated lenses directly, and codeLens/resolve passes them through intact.
    let cl_resp = client.request("textDocument/codeLens", code_lens_params(uri));
    let lenses: Vec<CodeLens> =
        serde_json::from_value(cl_resp.result.expect("lenses")).expect("parse lenses");
    assert_eq!(lenses.len(), 1, "expected one code lens");
    let resolve_resp = client.request(
        "codeLens/resolve",
        serde_json::to_value(&lenses[0]).expect("serialize lens"),
    );
    let resolved: CodeLens =
        serde_json::from_value(resolve_resp.result.expect("resolved lens")).expect("parse lens");
    assert_eq!(
        resolved, lenses[0],
        "codeLens/resolve must pass lens through intact"
    );
    let cmd = resolved.command.expect("lens command");
    assert_eq!(cmd.title, "初始化连接池", "expected translated title");
    assert_eq!(
        cmd.command, SHOW_TRANSLATION_COMMAND,
        "expected showTranslation command"
    );

    // executeCommand -> window/showMessageRequest card.
    let exec_id = client.send_request(
        "workspace/executeCommand",
        serde_json::to_value(ExecuteCommandParams {
            command: cmd.command,
            arguments: cmd.arguments.unwrap_or_default(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("exec params"),
    );
    let card_msg = client.recv();
    assert!(
        matches!(card_msg, Message::Request(ref r) if r.method == "window/showMessageRequest"),
        "expected showMessageRequest card, got: {card_msg:?}"
    );
    let exec_resp = client.recv();
    assert!(
        matches!(exec_resp, Message::Response(ref r) if r.id == exec_id && r.error.is_none()),
        "expected ok exec response, got: {exec_resp:?}"
    );
}

#[test]
fn standalone_lsp_e2e_hot_reload_method_not_found_and_did_close() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "热重载后的译文", 0).await;
        srv
    });

    let base_url = format!("{}/v1", mock_server.uri());
    let mut cfg = mock_openai_config(base_url.clone());
    cfg.browse.mode = BrowseMode::Off;

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri_str = "file:///tmp/reload.rs";
    let uri = uri_str.parse::<Uri>().expect("uri");
    client.open_rust(&uri, "// Reloadable comment\nfn f() {}\n");

    // 1. With browse.mode = Off, codeLens returns [].
    let cl_off: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_off"),
    )
    .expect("parse cl_off");
    assert!(cl_off.is_empty(), "mode=Off must return no lenses");

    // 2. Hot-reload via didChangeConfiguration including mock providers and codeLens mode.
    let mut reloaded_cfg = mock_openai_config(base_url);
    reloaded_cfg.browse.mode = BrowseMode::CodeLens;
    reloaded_cfg.cache.max_memory_entries = 64;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&reloaded_cfg).expect("serialize cfg") }),
    );

    let mut refresh_methods = Vec::new();
    for _ in 0..2 {
        match client.recv_timeout(Duration::from_secs(2)) {
            Message::Request(req) => refresh_methods.push(req.method),
            other => panic!("expected workspace refresh request, got {other:?}"),
        }
    }
    assert_eq!(
        refresh_methods,
        vec![
            "workspace/inlayHint/refresh".to_owned(),
            "workspace/codeLens/refresh".to_owned(),
        ],
        "expected both refresh requests on config reload"
    );

    let cl_on: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_on"),
    )
    .expect("parse cl_on");
    assert_eq!(cl_on.len(), 1, "codeLens must activate after hot reload");
    assert_eq!(
        cl_on[0].command.as_ref().map(|c| c.title.as_str()),
        Some("热重载后的译文"),
        "hot-reloaded provider must translate comment"
    );

    // 3. Unknown method returns MethodNotFound (-32601).
    let unknown_resp = client.request("rstrans/nonExistentMethod", json!({}));
    assert_eq!(
        unknown_resp.error.expect("must return error").code,
        -32601,
        "unknown method must return MethodNotFound (-32601)"
    );

    // 4. didClose evicts document so subsequent codeLens returns [].
    client.notify(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": uri_str } }),
    );
    let cl_closed: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_closed"),
    )
    .expect("parse cl_closed");
    assert!(cl_closed.is_empty(), "didClose must evict document");

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_did_change_configuration_reverts_deleted_field_to_default() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "默认行为验证", 0).await;
        srv
    });

    let base_url = format!("{}/v1", mock_server.uri());
    let mut cfg = mock_openai_config(base_url.clone());
    cfg.browse.mode = BrowseMode::Off;

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/revert_default.rs".parse().expect("uri");
    client.open_rust(&uri, "// Revert check\nfn f() {}\n");

    // Send only custom providers while omitting `browse` -> reverts browse.mode to default (CodeLens).
    let providers_only =
        serde_json::to_value(mock_openai_config(base_url).providers).expect("serialize providers");
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "providers": providers_only } }),
    );
    let _ = client.recv(); // inlayHint/refresh
    let _ = client.recv(); // codeLens/refresh

    let lenses: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("lenses"),
    )
    .expect("parse lenses");
    assert_eq!(
        lenses.len(),
        1,
        "omitted browse must revert to default CodeLens"
    );
    assert_eq!(
        lenses[0].command.as_ref().map(|c| c.title.as_str()),
        Some("默认行为验证"),
        "supplied custom provider must remain active"
    );

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_invalid_params_unknown_command_and_empty_show_translation() {
    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, ZedConfig::default());
    client.initialize(json!({ "capabilities": {} }));

    let bad_hover = client.request("textDocument/hover", json!({ "bad": true }));
    assert_eq!(
        bad_hover.error.expect("invalid hover params").code,
        -32602,
        "invalid hover params must return InvalidParams (-32602)"
    );

    let bad_exec = client.request("workspace/executeCommand", json!({ "missing": 1 }));
    assert_eq!(
        bad_exec.error.expect("invalid exec params").code,
        -32602,
        "invalid executeCommand params must return InvalidParams (-32602)"
    );

    let unknown_cmd = client.request(
        "workspace/executeCommand",
        json!({ "command": "rstrans.doesNotExist", "arguments": [] }),
    );
    assert_eq!(
        unknown_cmd.error.expect("unknown command").code,
        -32602,
        "unknown command must return InvalidParams (-32602)"
    );

    let empty_show = client.request(
        "workspace/executeCommand",
        json!({ "command": SHOW_TRANSLATION_COMMAND, "arguments": [] }),
    );
    assert_eq!(
        empty_show.error.expect("empty showTranslation args").code,
        -32602,
        "empty rstrans.showTranslation args must return InvalidParams (-32602)"
    );

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_cache_commands_report_actual_db_path_and_reload_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("custom-cache.sqlite3");
    let state = Arc::new(
        ServerState::new_with_workspace(
            CacheBackend::Persistent(db_path.clone()),
            ZedConfig::default(),
            Some(tmp.path().to_path_buf()),
        )
        .expect("server state"),
    );
    let mut client = TestLspClient::start(state);
    client.initialize(json!({ "capabilities": {} }));

    for cmd in [
        CACHE_STATS_COMMAND,
        CLEAR_CACHE_COMMAND,
        RELOAD_CONFIG_COMMAND,
    ] {
        let req_id = client.send_request(
            "workspace/executeCommand",
            serde_json::to_value(ExecuteCommandParams {
                command: cmd.to_owned(),
                arguments: vec![],
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            })
            .expect("exec"),
        );

        let expects_refresh = cmd == CLEAR_CACHE_COMMAND || cmd == RELOAD_CONFIG_COMMAND;
        let expected_msgs = if expects_refresh { 4 } else { 2 };
        let mut saw_notif = false;
        let mut saw_resp = false;
        let mut refresh_count = 0_usize;
        for _ in 0..expected_msgs {
            match client.recv_timeout(Duration::from_secs(2)) {
                Message::Notification(n) if n.method == "window/showMessage" => {
                    if cmd == CACHE_STATS_COMMAND {
                        let msg = n.params["message"].as_str().expect("message");
                        assert!(
                            msg.contains(&db_path.display().to_string()),
                            "cacheStats must report actual db path, got: {msg}"
                        );
                    }
                    saw_notif = true;
                }
                Message::Request(req)
                    if req.method == "workspace/inlayHint/refresh"
                        || req.method == "workspace/codeLens/refresh" =>
                {
                    refresh_count += 1;
                }
                Message::Response(r) => {
                    assert_eq!(r.id, req_id, "response id must match");
                    assert!(r.error.is_none(), "command {cmd} failed: {:?}", r.error);
                    saw_resp = true;
                }
                other => panic!("unexpected message for {cmd}: {other:?}"),
            }
        }
        assert!(saw_notif && saw_resp, "missing notif or resp for {cmd}");
        assert_eq!(
            refresh_count,
            if expects_refresh { 2 } else { 0 },
            "unexpected refresh count for {cmd}"
        );
    }

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_cancel_request_returns_request_canceled_error() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "延迟译文", 400).await;
        srv
    });

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/cancel_e2e.rs".parse().expect("uri");
    client.open_rust(&uri, "// Slow comment to cancel\nfn main() {}\n");

    let req_id = client.send_request(
        "textDocument/inlayHint",
        serde_json::to_value(InlayHintParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 0), Position::new(1, 0)),
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("inlay params"),
    );

    std::thread::sleep(Duration::from_millis(30));
    client.notify("$/cancelRequest", json!({ "id": req_id }));

    let resp = match client.recv_timeout(Duration::from_millis(250)) {
        Message::Response(r) => r,
        other => panic!("expected response, got {other:?}"),
    };
    assert_eq!(resp.id, req_id, "cancelled response id must match");
    assert_eq!(
        resp.error.expect("must return RequestCanceled error").code,
        -32800,
        "must return RequestCanceled (-32800)"
    );

    client.shutdown();
}
