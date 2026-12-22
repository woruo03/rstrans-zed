//! End-to-end tests covering standalone `rstrans-lsp` and `rstrans-lsp proxy` over real LSP frames.

use std::sync::Arc;
use std::time::Duration;

use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::{
    CodeLens, CodeLensParams, DidChangeTextDocumentParams, DidOpenTextDocumentParams,
    ExecuteCommandParams, HoverParams, InlayHint, InlayHintParams, Position, Range,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, Uri, VersionedTextDocumentIdentifier,
};
use rstrans_cache::{CacheBackend, TranslationCache};
use rstrans_engine::TranslationEngine;
use rstrans_protocol::config::{ProviderConfig, ProviderType};
use serde_json::{Value, json};
use tokio::io::{BufReader, duplex};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use rstrans_lsp::config::{BrowseMode, ZedConfig};
use rstrans_lsp::features::code_lens::SHOW_TRANSLATION_COMMAND;
use rstrans_lsp::proxy::intercept::ProxyInterceptor;
use rstrans_lsp::proxy::{read_lsp_frame, run_proxy_io, write_lsp_frame};
use rstrans_lsp::server::{ServerState, run_connection};
use rstrans_lsp::store::CacheStoreAdapter;

fn mock_openai_config(base_url: String) -> ZedConfig {
    let mut cfg = ZedConfig {
        providers: vec![ProviderConfig {
            id: "mock-llm".to_owned(),
            r#type: ProviderType::OpenaiCompatible,
            enabled: true,
            mirror: None,
            base_url: Some(base_url),
            model: Some("test-model".to_owned()),
            api_key_secret: None,
            api_key_env: None,
            api_key: Some("test-key".to_owned()),
            rate_limit: None,
            batch: None,
            timeout_ms: Some(5_000),
        }],
        ..ZedConfig::default()
    };
    cfg.languages.target = "zh-CN".to_owned();
    cfg.hover.enabled = true;
    cfg.browse.mode = BrowseMode::Both;
    cfg
}

async fn mount_openai_translation(server: &MockServer, translated: &str, delay_ms: u64) {
    let body = json!({
        "choices": [{
            "message": {
                "content": translated
            }
        }]
    });
    let mut template = ResponseTemplate::new(200).set_body_json(body);
    if delay_ms > 0 {
        template = template.set_delay(Duration::from_millis(delay_ms));
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(template)
        .mount(server)
        .await;
}

#[test]
#[allow(clippy::too_many_lines)]
fn standalone_lsp_e2e_hover_inlay_hint_and_code_lens() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "初始化连接池", 0).await;
        srv
    });

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("server state"));
    let (client_conn, server_conn) = Connection::memory();

    let server_handle = std::thread::spawn(move || {
        let server_rt = tokio::runtime::Runtime::new().expect("server rt");
        run_connection(&server_conn, &state, &server_rt).expect("server loop");
    });

    // 1. Initialize handshake
    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            json!({ "capabilities": {} }),
        )))
        .expect("send initialize");
    let init_resp = client_conn.receiver.recv().expect("recv init");
    assert!(matches!(init_resp, Message::Response(ref r) if r.error.is_none()));
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .expect("send initialized");

    let uri: Uri = "file:///tmp/pool.rs".parse().expect("uri");

    // 2. didOpen + incremental didChange
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            serde_json::to_value(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "rust".to_owned(),
                    version: 1,
                    text: "// Initialize pool\nfn init_pool() {}\n".to_owned(),
                },
            })
            .expect("didOpen"),
        )))
        .expect("send didOpen");

    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didChange".to_owned(),
            serde_json::to_value(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: Some(Range::new(Position::new(0, 14), Position::new(0, 18))),
                    range_length: None,
                    text: "connection pool".to_owned(),
                }],
            })
            .expect("didChange"),
        )))
        .expect("send didChange");

    // 3. Hover on comment -> translated
    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "textDocument/hover".to_owned(),
            serde_json::to_value(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(0, 5),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            })
            .expect("hover"),
        )))
        .expect("send hover");

    let hover_msg = client_conn.receiver.recv().expect("recv hover");
    let Message::Response(hover_resp) = hover_msg else {
        panic!("expected hover response");
    };
    let hover_json = hover_resp.result.expect("hover result");
    let hover_val = hover_json["contents"]["value"].as_str().expect("hover md");
    assert!(hover_val.contains("初始化连接池"), "hover got: {hover_val}");

    // 4. Hover on code symbol (`init_pool`) -> null (must not obstruct rust-analyzer)
    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(3),
            "textDocument/hover".to_owned(),
            serde_json::to_value(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(1, 5),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            })
            .expect("symbol hover"),
        )))
        .expect("send symbol hover");
    let sym_msg = client_conn.receiver.recv().expect("recv sym hover");
    let Message::Response(sym_resp) = sym_msg else {
        panic!("expected response");
    };
    assert_eq!(sym_resp.result, Some(Value::Null));

    // 5. InlayHint + resolve
    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(4),
            "textDocument/inlayHint".to_owned(),
            serde_json::to_value(InlayHintParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(0, 0), Position::new(2, 0)),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            })
            .expect("inlayHint"),
        )))
        .expect("send inlayHint");
    let Message::Response(ih_resp) = client_conn.receiver.recv().expect("recv inlayHint") else {
        panic!("expected inlayHint response");
    };
    let hints: Vec<InlayHint> =
        serde_json::from_value(ih_resp.result.expect("hints")).expect("parse hints");
    assert_eq!(hints.len(), 1);
    assert!(hints[0].text_edits.is_none());

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(5),
            "inlayHint/resolve".to_owned(),
            serde_json::to_value(&hints[0]).expect("resolve hint"),
        )))
        .expect("send inlayHint/resolve");
    let Message::Response(ih_res_resp) = client_conn.receiver.recv().expect("recv resolve") else {
        panic!("expected resolve response");
    };
    let resolved_hint: InlayHint =
        serde_json::from_value(ih_res_resp.result.expect("resolved")).expect("parse resolved");
    match resolved_hint.label {
        lsp_types::InlayHintLabel::String(ref s) => assert_eq!(s, "初始化连接池"),
        lsp_types::InlayHintLabel::LabelParts(_) => panic!("expected string inlay hint label"),
    }

    // 6. CodeLens + resolve + executeCommand -> window/showMessageRequest card
    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(6),
            "textDocument/codeLens".to_owned(),
            serde_json::to_value(CodeLensParams {
                text_document: TextDocumentIdentifier { uri },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            })
            .expect("codeLens"),
        )))
        .expect("send codeLens");
    let Message::Response(cl_resp) = client_conn.receiver.recv().expect("recv codeLens") else {
        panic!("expected codeLens response");
    };
    let lenses: Vec<CodeLens> =
        serde_json::from_value(cl_resp.result.expect("lenses")).expect("parse lenses");
    assert_eq!(lenses.len(), 1);

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(7),
            "codeLens/resolve".to_owned(),
            serde_json::to_value(&lenses[0]).expect("resolve lens"),
        )))
        .expect("send codeLens/resolve");
    let Message::Response(cl_res_resp) = client_conn.receiver.recv().expect("recv cl resolve")
    else {
        panic!("expected cl resolve response");
    };
    let resolved_lens: CodeLens =
        serde_json::from_value(cl_res_resp.result.expect("resolved lens")).expect("parse lens");
    let cmd = resolved_lens.command.expect("lens command");
    assert_eq!(cmd.title, "初始化连接池");
    assert_eq!(cmd.command, SHOW_TRANSLATION_COMMAND);

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(8),
            "workspace/executeCommand".to_owned(),
            serde_json::to_value(ExecuteCommandParams {
                command: cmd.command,
                arguments: cmd.arguments.unwrap_or_default(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            })
            .expect("exec"),
        )))
        .expect("send exec");

    let card_msg = client_conn
        .receiver
        .recv()
        .expect("recv showMessageRequest");
    assert!(
        matches!(card_msg, Message::Request(ref r) if r.method == "window/showMessageRequest"),
        "expected showMessageRequest card, got: {card_msg:?}"
    );
    let _exec_resp = client_conn.receiver.recv().expect("recv exec resp");

    // 7. Graceful shutdown
    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(9),
            "shutdown".to_owned(),
            Value::Null,
        )))
        .expect("send shutdown");
    let _ = client_conn.receiver.recv();
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )))
        .expect("send exit");
    server_handle.join().expect("server thread joined");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn proxy_e2e_preserves_ra_actions_and_restores_code_action_diagnostics() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "将元素追加到集合末尾", 0).await;

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let runtime_cfg = cfg.to_runtime_config().expect("runtime cfg");
    let cache =
        TranslationCache::open(CacheBackend::InMemory, runtime_cfg.cache.clone()).expect("cache");
    let engine =
        TranslationEngine::new(runtime_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
    let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));

    let (mut zed_side_w, proxy_in_r) = duplex(16 * 1024);
    let (proxy_out_w, zed_side_r) = duplex(16 * 1024);
    let (proxy_to_srv_w, srv_in_r) = duplex(16 * 1024);
    let (mut srv_out_w, proxy_from_srv_r) = duplex(16 * 1024);

    let proxy_task = tokio::spawn(run_proxy_io(
        proxy_in_r,
        proxy_out_w,
        proxy_to_srv_w,
        proxy_from_srv_r,
        interceptor,
    ));

    let mut zed_reader = BufReader::new(zed_side_r);
    let mut srv_reader = BufReader::new(srv_in_r);

    // 1. Zed sends textDocument/hover -> reaches mock rust-analyzer unchanged
    let hover_req = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": "file:///tmp/main.rs" },
            "position": { "line": 3, "character": 8 }
        }
    });
    write_lsp_frame(
        &mut zed_side_w,
        &serde_json::to_vec(&hover_req).expect("ser"),
    )
    .await
    .expect("write hover");
    let srv_got = read_lsp_frame(&mut srv_reader)
        .await
        .expect("read")
        .expect("frame");
    assert_eq!(
        serde_json::from_slice::<Value>(&srv_got).expect("v"),
        hover_req
    );

    // 2. Mock rust-analyzer responds with custom `actions` field
    let ra_hover_resp = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "result": {
            "contents": {
                "kind": "markdown",
                "value": "```rust\npub fn push(&mut self, value: T)\n```\n\n---\n\nAppends an element to the back of a collection."
            },
            "range": { "start": { "line": 3, "character": 6 }, "end": { "line": 3, "character": 10 } },
            "actions": [
                { "title": "Go to Implementation", "command": "rust-analyzer.gotoLocation" }
            ]
        }
    });
    write_lsp_frame(
        &mut srv_out_w,
        &serde_json::to_vec(&ra_hover_resp).expect("ser"),
    )
    .await
    .expect("write ra hover");

    let zed_got_hover = read_lsp_frame(&mut zed_reader)
        .await
        .expect("read")
        .expect("frame");
    let patched: Value = serde_json::from_slice(&zed_got_hover).expect("parse patched");
    let md = patched["result"]["contents"]["value"].as_str().expect("md");
    assert!(
        md.contains("将元素追加到集合末尾"),
        "missing translation: {md}"
    );
    assert!(
        md.contains("pub fn push"),
        "missing original signature: {md}"
    );
    assert_eq!(
        patched["result"]["actions"][0]["title"], "Go to Implementation",
        "rust-analyzer custom actions MUST be preserved"
    );

    // 3. Mock server pushes publishDiagnostics -> phase 1 immediate original + phase 2 translated
    let diag_notif = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": "file:///tmp/main.rs",
            "diagnostics": [{
                "range": { "start": { "line": 5, "character": 0 }, "end": { "line": 5, "character": 4 } },
                "message": "expected semicolon"
            }]
        }
    });
    write_lsp_frame(
        &mut srv_out_w,
        &serde_json::to_vec(&diag_notif).expect("ser"),
    )
    .await
    .expect("write diag");

    let phase1: Value = serde_json::from_slice(
        &read_lsp_frame(&mut zed_reader)
            .await
            .expect("read p1")
            .expect("f1"),
    )
    .expect("p1");
    assert_eq!(
        phase1["params"]["diagnostics"][0]["message"],
        "expected semicolon"
    );

    let phase2: Value = serde_json::from_slice(
        &read_lsp_frame(&mut zed_reader)
            .await
            .expect("read p2")
            .expect("f2"),
    )
    .expect("p2");
    let translated_msg = phase2["params"]["diagnostics"][0]["message"]
        .as_str()
        .expect("p2 msg")
        .to_owned();
    assert!(
        translated_msg.contains("expected semicolon")
            && translated_msg.contains("将元素追加到集合末尾"),
        "phase 2 got: {translated_msg}"
    );

    // 4. Zed sends textDocument/codeAction carrying translated diagnostic -> proxy restores original!
    let code_action_req = json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": "file:///tmp/main.rs" },
            "range": { "start": { "line": 5, "character": 0 }, "end": { "line": 5, "character": 4 } },
            "context": {
                "diagnostics": [{
                    "range": { "start": { "line": 5, "character": 0 }, "end": { "line": 5, "character": 4 } },
                    "message": translated_msg
                }]
            }
        }
    });
    write_lsp_frame(
        &mut zed_side_w,
        &serde_json::to_vec(&code_action_req).expect("ser"),
    )
    .await
    .expect("write ca");

    let srv_got_ca: Value = serde_json::from_slice(
        &read_lsp_frame(&mut srv_reader)
            .await
            .expect("read ca")
            .expect("ca"),
    )
    .expect("ca");
    assert_eq!(
        srv_got_ca["params"]["context"]["diagnostics"][0]["message"], "expected semicolon",
        "diagnostic message must be restored to original English for backend Quick Fixes"
    );

    drop(zed_side_w);
    drop(srv_out_w);
    let _ = proxy_task.await;
}

#[test]
#[allow(clippy::too_many_lines)]
fn standalone_lsp_e2e_hot_reload_method_not_found_and_did_close() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mock_server = rt.block_on(async {
        let srv = MockServer::start().await;
        mount_openai_translation(&srv, "热重载后的译文", 0).await;
        srv
    });

    // Start with browse.mode = Off.
    let mut cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    cfg.browse.mode = BrowseMode::Off;

    let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("server state"));
    let (client_conn, server_conn) = Connection::memory();
    let server_handle = std::thread::spawn(move || {
        let server_rt = tokio::runtime::Runtime::new().expect("server rt");
        run_connection(&server_conn, &state, &server_rt).expect("server loop");
    });

    // Initialize with empty workspace.
    client_conn
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(1),
            method: "initialize".to_owned(),
            params: json!({ "capabilities": {} }),
        }))
        .expect("init");
    let _ = client_conn.receiver.recv().expect("init resp");
    client_conn
        .sender
        .send(Message::Notification(Notification {
            method: "initialized".to_owned(),
            params: json!({}),
        }))
        .expect("initialized");

    let uri_str = "file:///tmp/reload.rs";
    let uri = uri_str.parse::<Uri>().expect("uri");
    client_conn
        .sender
        .send(Message::Notification(Notification {
            method: "textDocument/didOpen".to_owned(),
            params: serde_json::to_value(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "rust".to_owned(),
                    version: 1,
                    text: "// Reloadable comment\nfn f() {}\n".to_owned(),
                },
            })
            .expect("didOpen"),
        }))
        .expect("send didOpen");

    // 1. With browse.mode = Off, codeLens returns [].
    client_conn
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(2),
            method: "textDocument/codeLens".to_owned(),
            params: serde_json::to_value(CodeLensParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            })
            .expect("cl"),
        }))
        .expect("send cl");
    let cl_off: Vec<lsp_types::CodeLens> = match client_conn.receiver.recv().expect("cl resp") {
        Message::Response(r) => serde_json::from_value(r.result.expect("res")).expect("lenses"),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(cl_off.len(), 0);

    // 2. Hot-reload via workspace/didChangeConfiguration to enable codeLens.
    client_conn
        .sender
        .send(Message::Notification(Notification {
            method: "workspace/didChangeConfiguration".to_owned(),
            params: json!({
                "settings": {
                    "browse": { "mode": "codeLens" }
                }
            }),
        }))
        .expect("didChangeConfiguration");

    // Server must immediately push workspace refresh requests so Zed switches modes without restart.
    let mut refresh_methods = Vec::new();
    for _ in 0..2 {
        match client_conn
            .receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("refresh req")
        {
            Message::Request(req) => refresh_methods.push(req.method),
            other => panic!("expected workspace refresh request, got {other:?}"),
        }
    }
    assert_eq!(
        refresh_methods,
        vec![
            "workspace/inlayHint/refresh".to_owned(),
            "workspace/codeLens/refresh".to_owned(),
        ]
    );

    client_conn
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(3),
            method: "textDocument/codeLens".to_owned(),
            params: serde_json::to_value(CodeLensParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            })
            .expect("cl2"),
        }))
        .expect("send cl2");
    let cl_on: Vec<lsp_types::CodeLens> = match client_conn.receiver.recv().expect("cl2 resp") {
        Message::Response(r) => serde_json::from_value(r.result.expect("res")).expect("lenses"),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(cl_on.len(), 1);

    // 3. Unknown method returns MethodNotFound (-32601).
    client_conn
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(4),
            method: "rstrans/nonExistentMethod".to_owned(),
            params: json!({}),
        }))
        .expect("unknown");
    match client_conn.receiver.recv().expect("unknown resp") {
        Message::Response(r) => {
            let err = r.error.expect("must return error");
            assert_eq!(err.code, lsp_server::ErrorCode::MethodNotFound as i32);
        }
        other => panic!("unexpected {other:?}"),
    }

    // 4. didClose evicts document so subsequent codeLens returns [].
    client_conn
        .sender
        .send(Message::Notification(Notification {
            method: "textDocument/didClose".to_owned(),
            params: json!({ "textDocument": { "uri": uri_str } }),
        }))
        .expect("didClose");

    client_conn
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(5),
            method: "textDocument/codeLens".to_owned(),
            params: serde_json::to_value(CodeLensParams {
                text_document: TextDocumentIdentifier { uri },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            })
            .expect("cl3"),
        }))
        .expect("send cl3");
    let cl_closed: Vec<lsp_types::CodeLens> = match client_conn.receiver.recv().expect("cl3 resp") {
        Message::Response(r) => serde_json::from_value(r.result.expect("res")).expect("lenses"),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(cl_closed.len(), 0);

    // Shutdown cleanly.
    client_conn
        .sender
        .send(Message::Request(Request {
            id: RequestId::from(99),
            method: "shutdown".to_owned(),
            params: json!(null),
        }))
        .expect("shutdown");
    let _ = client_conn.receiver.recv().expect("shutdown resp");
    client_conn
        .sender
        .send(Message::Notification(Notification {
            method: "exit".to_owned(),
            params: json!(null),
        }))
        .expect("exit");
    server_handle.join().expect("join");
}

#[test]
fn standalone_lsp_e2e_cache_commands_and_reload_config() {
    use rstrans_lsp::server::{CACHE_STATS_COMMAND, CLEAR_CACHE_COMMAND, RELOAD_CONFIG_COMMAND};

    let cfg = ZedConfig::default();
    let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("server state"));
    let (client_conn, server_conn) = Connection::memory();

    let server_handle = std::thread::spawn(move || {
        let server_rt = tokio::runtime::Runtime::new().expect("server rt");
        run_connection(&server_conn, &state, &server_rt).expect("server loop");
    });

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            json!({ "capabilities": {} }),
        )))
        .expect("send init");
    let _ = client_conn.receiver.recv().expect("recv init");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .expect("send initialized");

    for (req_id, cmd) in [
        (2, CACHE_STATS_COMMAND),
        (3, CLEAR_CACHE_COMMAND),
        (4, RELOAD_CONFIG_COMMAND),
    ] {
        client_conn
            .sender
            .send(Message::Request(Request::new(
                RequestId::from(req_id),
                "workspace/executeCommand".to_owned(),
                serde_json::to_value(ExecuteCommandParams {
                    command: cmd.to_owned(),
                    arguments: vec![],
                    work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                })
                .expect("exec"),
            )))
            .expect("send exec");

        let expects_refresh = cmd == CLEAR_CACHE_COMMAND || cmd == RELOAD_CONFIG_COMMAND;
        let expected_msgs = if expects_refresh { 4 } else { 2 };
        let mut saw_notif = false;
        let mut saw_resp = false;
        let mut refresh_count = 0_usize;
        for _ in 0..expected_msgs {
            match client_conn
                .receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("recv msg")
            {
                Message::Notification(n) if n.method == "window/showMessage" => {
                    saw_notif = true;
                }
                Message::Request(req)
                    if req.method == "workspace/inlayHint/refresh"
                        || req.method == "workspace/codeLens/refresh" =>
                {
                    refresh_count += 1;
                }
                Message::Response(r) => {
                    assert_eq!(r.id, RequestId::from(req_id));
                    assert!(r.error.is_none(), "command {cmd} failed: {:?}", r.error);
                    saw_resp = true;
                }
                other => panic!("unexpected message for {cmd}: {other:?}"),
            }
        }
        assert!(saw_notif && saw_resp, "missing notif or resp for {cmd}");
        assert_eq!(refresh_count, if expects_refresh { 2 } else { 0 });
    }

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(99),
            "shutdown".to_owned(),
            Value::Null,
        )))
        .expect("shutdown");
    let _ = client_conn.receiver.recv().expect("recv shutdown");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )))
        .expect("exit");
    server_handle.join().expect("server thread exit");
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
    let state = Arc::new(ServerState::new(CacheBackend::InMemory, cfg).expect("server state"));
    let (client_conn, server_conn) = Connection::memory();
    let server_handle = std::thread::spawn(move || {
        let server_rt = tokio::runtime::Runtime::new().expect("server rt");
        run_connection(&server_conn, &state, &server_rt).expect("server loop");
    });

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            json!({ "capabilities": {} }),
        )))
        .expect("init");
    let _ = client_conn.receiver.recv().expect("init resp");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .expect("initialized");

    let uri: Uri = "file:///tmp/cancel_e2e.rs".parse().expect("uri");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            serde_json::to_value(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "rust".to_owned(),
                    version: 1,
                    text: "// Slow comment to cancel\nfn main() {}\n".to_owned(),
                },
            })
            .expect("open"),
        )))
        .expect("send open");

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(50),
            "textDocument/inlayHint".to_owned(),
            serde_json::to_value(InlayHintParams {
                text_document: TextDocumentIdentifier { uri },
                range: Range::new(Position::new(0, 0), Position::new(1, 0)),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            })
            .expect("inlay params"),
        )))
        .expect("send inlay");

    std::thread::sleep(Duration::from_millis(30));
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "$/cancelRequest".to_owned(),
            json!({ "id": 50 }),
        )))
        .expect("send cancel");

    let resp = match client_conn
        .receiver
        .recv_timeout(Duration::from_millis(250))
        .expect("cancelled request must respond promptly")
    {
        Message::Response(r) => r,
        other => panic!("expected response, got {other:?}"),
    };
    assert_eq!(resp.id, RequestId::from(50));
    let err = resp.error.expect("must return RequestCanceled error");
    assert_eq!(err.code, lsp_server::ErrorCode::RequestCanceled as i32);

    client_conn
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(99),
            "shutdown".to_owned(),
            Value::Null,
        )))
        .expect("shutdown");
    let _ = client_conn.receiver.recv().expect("recv shutdown");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )))
        .expect("exit");
    server_handle.join().expect("server thread exit");
}
