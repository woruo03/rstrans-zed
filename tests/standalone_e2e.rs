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

fn hover_params(uri: &Uri, line: u32, character: u32) -> Value {
    serde_json::to_value(HoverParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(line, character),
        },
        work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
    })
    .expect("hover params")
}

fn inlay_hint_params(uri: &Uri, start_line: u32, end_line: u32) -> Value {
    serde_json::to_value(InlayHintParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: Range::new(Position::new(start_line, 0), Position::new(end_line, 0)),
        work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
    })
    .expect("inlayHint params")
}

#[test]
fn standalone_lsp_e2e_hover_string_literals_and_display_modes() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "连接服务器超时", 0).await;
        srv
    });

    let base_url = format!("{}/v1", mock_server.uri());
    let mut cfg = mock_openai_config(base_url.clone());
    cfg.hover.content_mode = rstrans_protocol::config::HoverDisplayMode::Replace;

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/hover_str.rs".parse().expect("uri");
    client.open_rust(
        &uri,
        concat!(
            "fn run() {\n",
            "    let msg = \"Connection to server timed out\";\n",
            "    let url = \"https://example.com/status\";\n",
            "}\n",
        ),
    );

    // Meaningful string literal translates in Replace mode.
    let replace_resp = client.request("textDocument/hover", hover_params(&uri, 1, 20));
    let replace_md = replace_resp.result.expect("replace hover")["contents"]["value"]
        .as_str()
        .expect("md")
        .to_owned();
    assert_eq!(replace_md, "连接服务器超时");

    // Trivial URL string returns null when filter_trivial_strings is true.
    let url_resp = client.request("textDocument/hover", hover_params(&uri, 2, 20));
    assert_eq!(url_resp.result, Some(Value::Null));

    // Switch to AppendBelow via didChangeConfiguration -> original + translated.
    let mut append_cfg = mock_openai_config(base_url.clone());
    append_cfg.hover.content_mode = rstrans_protocol::config::HoverDisplayMode::AppendBelow;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&append_cfg).expect("cfg") }),
    );
    let _ = client.recv();
    let _ = client.recv();
    let append_md = client
        .request("textDocument/hover", hover_params(&uri, 1, 20))
        .result
        .expect("append hover")["contents"]["value"]
        .as_str()
        .expect("append md")
        .to_owned();
    assert!(
        append_md.starts_with("Connection to server timed out")
            && append_md.ends_with("连接服务器超时"),
        "expected original then translation, got: {append_md}"
    );

    // Switch to PrependAbove -> translated + original.
    let mut prepend_cfg = mock_openai_config(base_url);
    prepend_cfg.hover.content_mode = rstrans_protocol::config::HoverDisplayMode::PrependAbove;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&prepend_cfg).expect("cfg") }),
    );
    let _ = client.recv();
    let _ = client.recv();
    let prepend_md = client
        .request("textDocument/hover", hover_params(&uri, 1, 20))
        .result
        .expect("prepend hover")["contents"]["value"]
        .as_str()
        .expect("prepend md")
        .to_owned();
    assert!(
        prepend_md.starts_with("连接服务器超时")
            && prepend_md.ends_with("Connection to server timed out"),
        "expected translation then original, got: {prepend_md}"
    );

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_oversized_file_rejection_and_recovery() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "大文件恢复译文", 0).await;
        srv
    });

    let base_url = format!("{}/v1", mock_server.uri());
    let mut cfg = mock_openai_config(base_url.clone());
    cfg.extract.max_file_size_bytes = 1024;

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/oversized.rs".parse().expect("uri");
    let big_src = format!("// Oversized comment {}\nfn big() {{}}\n", "x".repeat(1200));
    client.open_rust(&uri, &big_src);

    // Oversized file yields empty codeLens and null hover.
    let cl_big: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_big"),
    )
    .expect("parse cl_big");
    assert_eq!(cl_big, Vec::<CodeLens>::new());
    assert_eq!(
        client
            .request("textDocument/hover", hover_params(&uri, 0, 5))
            .result,
        Some(Value::Null)
    );

    // Reopen at small size -> immediately indexed and translated.
    client.open_rust(&uri, "// Small reopened comment\nfn ok() {}\n");
    let cl_small: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_small"),
    )
    .expect("parse cl_small");
    assert_eq!(cl_small.len(), 1);
    assert_eq!(
        cl_small[0].command.as_ref().map(|c| c.title.as_str()),
        Some("大文件恢复译文")
    );

    // Grow via didChange past 1024 bytes -> evicted again.
    client.change_doc(
        &uri,
        2,
        vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: big_src,
        }],
    );
    let cl_evicted: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_evicted"),
    )
    .expect("parse cl_evicted");
    assert_eq!(cl_evicted, Vec::<CodeLens>::new());

    // Raise maxFileSizeBytes via didChangeConfiguration -> already-open doc re-indexes.
    let mut larger_cfg = mock_openai_config(base_url);
    larger_cfg.extract.max_file_size_bytes = 4096;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&larger_cfg).expect("larger cfg") }),
    );
    let _ = client.recv();
    let _ = client.recv();
    let cl_recovered: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl_recovered"),
    )
    .expect("parse cl_recovered");
    assert_eq!(cl_recovered.len(), 1);

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_merge_comments_and_code_lens_position_hot_reload() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "合并注释译文", 0).await;
        srv
    });

    let base_url = format!("{}/v1", mock_server.uri());
    let mut cfg = mock_openai_config(base_url.clone());
    cfg.browse.code_lens_layout = rstrans_lsp::config::CodeLensLayout::Block;
    cfg.browse.code_lens_position = rstrans_lsp::config::CodeLensPosition::Below;
    cfg.extract.merge_adjacent_line_comments = true;

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/merge_pos.rs".parse().expect("uri");
    client.open_rust(&uri, "// First line\n// Second line\nfn work() {}\n");

    // Block + Below on lines 0..1 -> placed on line 2.
    let below: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("below lenses"),
    )
    .expect("parse below");
    assert_eq!(below.len(), 1);
    assert_eq!(below[0].range.start.line, 2);

    // Switch to Above -> placed on line 0.
    let mut above_cfg = mock_openai_config(base_url);
    above_cfg.browse.code_lens_layout = rstrans_lsp::config::CodeLensLayout::Block;
    above_cfg.browse.code_lens_position = rstrans_lsp::config::CodeLensPosition::Above;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&above_cfg).expect("above cfg") }),
    );
    let _ = client.recv();
    let _ = client.recv();

    let above: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("above lenses"),
    )
    .expect("parse above");
    assert_eq!(above.len(), 1);
    assert_eq!(above[0].range.start.line, 0);

    // Disable merge_adjacent_line_comments -> 2 independent CodeLens entries.
    let mut split_cfg = above_cfg;
    split_cfg.extract.merge_adjacent_line_comments = false;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&split_cfg).expect("split cfg") }),
    );
    let _ = client.recv();
    let _ = client.recv();

    let split: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("split lenses"),
    )
    .expect("parse split");
    assert_eq!(split.len(), 2);

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_direct_exit_without_shutdown_terminates_cleanly() {
    let (client_conn, server_conn) = lsp_server::Connection::memory();
    let state =
        Arc::new(ServerState::new(CacheBackend::InMemory, ZedConfig::default()).expect("state"));
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        rstrans_lsp::server::run_connection(&server_conn, &state, &rt).expect("run_connection");
    });

    client_conn
        .sender
        .send(Message::Request(lsp_server::Request::new(
            lsp_server::RequestId::from(1),
            "initialize".to_owned(),
            json!({ "capabilities": {} }),
        )))
        .expect("send init");
    let init_msg = client_conn
        .receiver
        .recv_timeout(Duration::from_secs(3))
        .expect("recv init");
    assert!(matches!(init_msg, Message::Response(r) if r.error.is_none()));

    client_conn
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .expect("send initialized");
    client_conn
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "exit".to_owned(),
            Value::Null,
        )))
        .expect("send direct exit");

    handle
        .join()
        .expect("server thread must exit cleanly on direct exit");
}

#[test]
fn standalone_lsp_e2e_initialize_project_standalone_overrides_init_options() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "项目独立配置生效", 0).await;
        srv
    });

    let ws = tempfile::tempdir().expect("ws tempdir");
    let zed_dir = ws.path().join(".zed");
    std::fs::create_dir_all(&zed_dir).expect("mkdir .zed");
    let standalone_cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    std::fs::write(
        zed_dir.join("rstrans.json"),
        serde_json::to_string_pretty(&standalone_cfg).expect("serialize standalone"),
    )
    .expect("write .zed/rstrans.json");

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, ZedConfig::default());
    let init_resp = client.initialize(json!({
        "capabilities": {},
        "workspaceFolders": [{ "uri": format!("file://{}", ws.path().display()), "name": "ws" }],
        "initializationOptions": { "browse": { "mode": "off" } }
    }));
    assert!(init_resp.error.is_none());

    let uri: Uri = "file:///tmp/precedence.rs".parse().expect("uri");
    client.open_rust(
        &uri,
        "// Check project standalone precedence\nfn main() {}\n",
    );

    let lenses: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("lenses"),
    )
    .expect("parse lenses");
    assert_eq!(lenses.len(), 1);
    assert_eq!(
        lenses[0].command.as_ref().map(|c| c.title.as_str()),
        Some("项目独立配置生效")
    );

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_persistent_cache_hit_survives_provider_outage() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "持久缓存命中", 0).await;
        srv
    });

    let dir = tempfile::tempdir().expect("cache tempdir");
    let db_path = dir.path().join("shared.sqlite3");
    let base_url = format!("{}/v1", mock_server.uri());
    let uri: Uri = "file:///tmp/cached.rs".parse().expect("uri");
    let source = "// Cache across restart\nfn run() {}\n";

    // Session 1: populate persistent SQLite cache via mock provider.
    {
        let cfg = mock_openai_config(base_url.clone());
        let mut client =
            TestLspClient::start_with_config(CacheBackend::Persistent(db_path.clone()), cfg);
        client.initialize(json!({ "capabilities": {} }));
        client.open_rust(&uri, source);
        let lenses: Vec<CodeLens> = serde_json::from_value(
            client
                .request("textDocument/codeLens", code_lens_params(&uri))
                .result
                .expect("session 1 lenses"),
        )
        .expect("parse lenses");
        assert_eq!(lenses.len(), 1);
        assert_eq!(
            lenses[0].command.as_ref().map(|c| c.title.as_str()),
            Some("持久缓存命中")
        );
        client.shutdown();
    }

    // Break upstream provider with HTTP 500.
    rt.block_on(async {
        mock_server.reset().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;
    });

    // Session 2: fresh ServerState on same SQLite DB still translates from disk cache.
    let cfg2 = mock_openai_config(base_url);
    let mut client2 = TestLspClient::start_with_config(CacheBackend::Persistent(db_path), cfg2);
    client2.initialize(json!({ "capabilities": {} }));
    client2.open_rust(&uri, source);

    let lenses2: Vec<CodeLens> = serde_json::from_value(
        client2
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("session 2 lenses"),
    )
    .expect("parse lenses2");
    assert_eq!(lenses2.len(), 1);
    assert_eq!(
        lenses2[0].command.as_ref().map(|c| c.title.as_str()),
        Some("持久缓存命中")
    );
    let hover2 = client2
        .request("textDocument/hover", hover_params(&uri, 0, 5))
        .result
        .expect("hover2")["contents"]["value"]
        .as_str()
        .expect("hover2 md")
        .to_owned();
    assert_eq!(hover2, "持久缓存命中");

    client2.shutdown();
}

#[test]
fn standalone_lsp_e2e_browse_modes_inlay_only_range_filter_and_code_lens_only() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "区间译文", 0).await;
        srv
    });

    let base_url = format!("{}/v1", mock_server.uri());
    let mut cfg = mock_openai_config(base_url.clone());
    cfg.browse.mode = BrowseMode::InlayHint;

    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/range_filter.rs".parse().expect("uri");
    client.open_rust(
        &uri,
        concat!(
            "// Top comment\n",
            "fn a() {}\n",
            "\n\n\n\n\n\n",
            "// Bottom comment\n",
            "fn b() {}\n",
        ),
    );

    // InlayHint mode disables codeLens and respects the requested line range.
    let cl: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("cl"),
    )
    .expect("parse cl");
    assert_eq!(cl, Vec::<CodeLens>::new());

    let hints_top: Vec<InlayHint> = serde_json::from_value(
        client
            .request("textDocument/inlayHint", inlay_hint_params(&uri, 0, 2))
            .result
            .expect("hints_top"),
    )
    .expect("parse hints_top");
    assert_eq!(hints_top.len(), 1);
    assert_eq!(hints_top[0].position.line, 0);

    // Switch to CodeLens-only mode -> inlayHint returns [] while codeLens returns both blocks.
    let mut cl_cfg = mock_openai_config(base_url);
    cl_cfg.browse.mode = BrowseMode::CodeLens;
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": serde_json::to_value(&cl_cfg).expect("cl_cfg") }),
    );
    let _ = client.recv();
    let _ = client.recv();

    let hints_disabled: Vec<InlayHint> = serde_json::from_value(
        client
            .request("textDocument/inlayHint", inlay_hint_params(&uri, 0, 10))
            .result
            .expect("hints_disabled"),
    )
    .expect("parse hints_disabled");
    assert!(
        hints_disabled.is_empty(),
        "inlayHint must return empty in CodeLens-only mode"
    );

    let lenses_all: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&uri))
            .result
            .expect("lenses_all"),
    )
    .expect("parse lenses_all");
    assert_eq!(lenses_all.len(), 2);

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_cancel_hover_then_continue_serving_requests() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "取消后继续服务", 300).await;
        srv
    });

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let uri: Uri = "file:///tmp/cancel_recover.rs".parse().expect("uri");
    client.open_rust(&uri, "// Slow hover comment\nfn main() {}\n");

    let req_id = client.send_request("textDocument/hover", hover_params(&uri, 0, 5));
    std::thread::sleep(Duration::from_millis(25));
    client.notify("$/cancelRequest", json!({ "id": req_id }));

    let canceled = match client.recv_timeout(Duration::from_millis(250)) {
        Message::Response(r) => r,
        other => panic!("expected response, got {other:?}"),
    };
    assert_eq!(canceled.id, req_id);
    assert_eq!(canceled.error.expect("canceled").code, -32800);

    // Follow-up normal request completes cleanly after cancellation.
    let ok_resp = client.request("textDocument/hover", hover_params(&uri, 0, 5));
    assert!(ok_resp.error.is_none());
    let md = ok_resp.result.expect("hover result")["contents"]["value"]
        .as_str()
        .expect("hover md")
        .to_owned();
    assert_eq!(md, "取消后继续服务");

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_client_refresh_capabilities_suppress_unsupported_refreshes() {
    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, ZedConfig::default());
    client.initialize(json!({
        "capabilities": {
            "workspace": {
                "inlayHint": { "refreshSupport": false },
                "codeLens": { "refreshSupport": false }
            }
        }
    }));

    // Trigger didChangeConfiguration -> must NOT emit refresh requests.
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "browse": { "mode": "both" } } }),
    );

    // Clear cache -> emits only window/showMessage + ok response (zero refreshes).
    let clear_id = client.send_request(
        "workspace/executeCommand",
        serde_json::to_value(ExecuteCommandParams {
            command: CLEAR_CACHE_COMMAND.to_owned(),
            arguments: vec![],
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("clear params"),
    );
    let mut saw_notif = false;
    let mut saw_resp = false;
    for _ in 0..2 {
        match client.recv_timeout(Duration::from_secs(2)) {
            Message::Notification(n) if n.method == "window/showMessage" => saw_notif = true,
            Message::Response(r) if r.id == clear_id && r.error.is_none() => saw_resp = true,
            other => panic!("unexpected refresh or message when refreshSupport=false: {other:?}"),
        }
    }
    assert!(saw_notif && saw_resp);

    // Reload config -> emits only window/showMessage + ok response (zero refreshes).
    let reload_id = client.send_request(
        "workspace/executeCommand",
        serde_json::to_value(ExecuteCommandParams {
            command: RELOAD_CONFIG_COMMAND.to_owned(),
            arguments: vec![],
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        })
        .expect("reload params"),
    );
    let mut saw_reload_notif = false;
    let mut saw_reload_resp = false;
    for _ in 0..2 {
        match client.recv_timeout(Duration::from_secs(2)) {
            Message::Notification(n) if n.method == "window/showMessage" => {
                saw_reload_notif = true;
            }
            Message::Response(r) if r.id == reload_id && r.error.is_none() => {
                saw_reload_resp = true;
            }
            other => panic!("unexpected refresh or message on reload: {other:?}"),
        }
    }
    assert!(saw_reload_notif && saw_reload_resp);

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_multi_document_isolation_and_did_close() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "多文档译文", 0).await;
        srv
    });

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut client = TestLspClient::start_with_config(CacheBackend::InMemory, cfg);
    client.initialize(json!({ "capabilities": {} }));

    let rs_uri: Uri = "file:///tmp/doc_a.rs".parse().expect("rs uri");
    let py_uri: Uri = "file:///tmp/doc_b.py".parse().expect("py uri");
    client.open_rust(&rs_uri, "// Rust comment\nfn a() {}\n");
    client.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": py_uri.as_str(),
                "languageId": "python",
                "version": 1,
                "text": "# Python comment\ndef b():\n    pass\n"
            }
        }),
    );

    let rs_lenses: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&rs_uri))
            .result
            .expect("rs lenses"),
    )
    .expect("parse rs lenses");
    let py_lenses: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&py_uri))
            .result
            .expect("py lenses"),
    )
    .expect("parse py lenses");
    assert_eq!(rs_lenses.len(), 1);
    assert_eq!(py_lenses.len(), 1);

    // Closing Rust doc must not affect the still-open Python doc.
    client.notify(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": rs_uri.as_str() } }),
    );
    let rs_after: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&rs_uri))
            .result
            .expect("rs after close"),
    )
    .expect("parse rs after");
    let py_after: Vec<CodeLens> = serde_json::from_value(
        client
            .request("textDocument/codeLens", code_lens_params(&py_uri))
            .result
            .expect("py after close"),
    )
    .expect("parse py after");
    assert_eq!(rs_after, Vec::<CodeLens>::new());
    assert_eq!(py_after.len(), 1);

    client.shutdown();
}

#[test]
fn standalone_lsp_e2e_duplicate_request_id_cancels_earlier_flight() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "重复ID后者胜出", 200).await;
        srv
    });

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("state"));
    let (client_conn, server_conn) = lsp_server::Connection::memory();
    let handle = std::thread::spawn(move || {
        let srv_rt = tokio::runtime::Runtime::new().expect("srv_rt");
        rstrans_lsp::server::run_connection(&server_conn, &state, &srv_rt).expect("run_connection");
    });

    let send_req = |id: i32, method: &str, params: Value| {
        client_conn
            .sender
            .send(Message::Request(lsp_server::Request::new(
                lsp_server::RequestId::from(id),
                method.to_owned(),
                params,
            )))
            .expect("send req");
    };
    send_req(1, "initialize", json!({ "capabilities": {} }));
    let _ = client_conn
        .receiver
        .recv_timeout(Duration::from_secs(3))
        .expect("init resp");
    client_conn
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .expect("initialized");

    let uri: Uri = "file:///tmp/dup_id.rs".parse().expect("uri");
    client_conn
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({
                "textDocument": {
                    "uri": uri.as_str(),
                    "languageId": "rust",
                    "version": 1,
                    "text": "// Duplicate id test comment\n"
                }
            }),
        )))
        .expect("didOpen");

    // Issue two hover requests with the exact same RequestId=99.
    send_req(99, "textDocument/hover", hover_params(&uri, 0, 5));
    std::thread::sleep(Duration::from_millis(20));
    send_req(99, "textDocument/hover", hover_params(&uri, 0, 5));

    let mut saw_canceled = false;
    let mut saw_ok = false;
    for _ in 0..2 {
        match client_conn
            .receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("recv dup id resp")
        {
            Message::Response(r) => {
                assert_eq!(r.id, lsp_server::RequestId::from(99));
                if let Some(err) = r.error {
                    assert_eq!(err.code, -32800);
                    saw_canceled = true;
                } else {
                    assert!(
                        r.result.expect("hover ok")["contents"]["value"]
                            .as_str()
                            .expect("md")
                            .contains("重复ID后者胜出")
                    );
                    saw_ok = true;
                }
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    assert!(
        saw_canceled && saw_ok,
        "earlier duplicate id must cancel and newer must succeed"
    );

    send_req(2, "shutdown", Value::Null);
    let _ = client_conn
        .receiver
        .recv_timeout(Duration::from_secs(3))
        .expect("shutdown resp");
    client_conn
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "exit".to_owned(),
            Value::Null,
        )))
        .expect("exit");
    handle.join().expect("server thread join");
}
