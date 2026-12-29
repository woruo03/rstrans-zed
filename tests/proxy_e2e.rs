//! End-to-end tests for `rstrans-lsp proxy` over real LSP JSON-RPC stdio frames.

mod common;
#[path = "common/proxy_harness.rs"]
mod proxy_harness;

use serde_json::json;
use wiremock::MockServer;

use common::{mock_openai_config, mount_openai_translation};
use proxy_harness::TestProxyHarness;

#[tokio::test]
async fn proxy_e2e_preserves_ra_actions_and_restores_code_action_diagnostics() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "将元素追加到集合末尾", 0).await;

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut harness = TestProxyHarness::spawn(cfg);

    // 1. Zed sends textDocument/hover -> reaches mock rust-analyzer unchanged.
    let hover_req = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": "file:///tmp/main.rs" },
            "position": { "line": 3, "character": 8 }
        }
    });
    harness.send_from_zed(&hover_req).await;
    assert_eq!(harness.recv_at_server().await, hover_req);

    // 2. Mock rust-analyzer responds with custom `actions` field.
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
    harness.send_from_server(&ra_hover_resp).await;

    let patched = harness.recv_at_zed().await;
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

    // 3. Mock server pushes publishDiagnostics -> phase 1 immediate original + phase 2 translated.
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
    harness.send_from_server(&diag_notif).await;

    let phase1 = harness.recv_at_zed().await;
    assert_eq!(
        phase1["params"]["diagnostics"][0]["message"],
        "expected semicolon"
    );

    let phase2 = harness.recv_at_zed().await;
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
    harness.send_from_zed(&code_action_req).await;

    let srv_got_ca = harness.recv_at_server().await;
    assert_eq!(
        srv_got_ca["params"]["context"]["diagnostics"][0]["message"], "expected semicolon",
        "diagnostic message must be restored to original English for backend Quick Fixes"
    );

    harness.finish().await;
}

#[tokio::test]
async fn proxy_e2e_handles_string_rpc_ids_and_cancel_request() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "不应返回此译文", 400).await;

    let mut cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    cfg.proxy.hover_timeout_ms = 2_000;
    let mut harness = TestProxyHarness::spawn(cfg);

    let hover_req = json!({
        "jsonrpc": "2.0",
        "id": "hover-str-1",
        "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": "file:///tmp/cancel.rs" },
            "position": { "line": 0, "character": 0 }
        }
    });
    harness.send_from_zed(&hover_req).await;
    assert_eq!(harness.recv_at_server().await, hover_req);

    let hover_resp = json!({
        "jsonrpc": "2.0",
        "id": "hover-str-1",
        "result": {
            "contents": { "kind": "markdown", "value": "Original string-id hover." }
        }
    });
    harness.send_from_server(&hover_resp).await;

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let cancel_notif = json!({
        "jsonrpc": "2.0",
        "method": "$/cancelRequest",
        "params": { "id": "hover-str-1" }
    });
    harness.send_from_zed(&cancel_notif).await;
    assert_eq!(harness.recv_at_server().await, cancel_notif);

    let received = harness.recv_at_zed().await;
    assert_eq!(received["id"], "hover-str-1");
    let md = received["result"]["contents"]["value"]
        .as_str()
        .expect("md");
    assert_eq!(md, "Original string-id hover.");

    harness.finish().await;
}

fn write_proxy_mode(cfg_file: &std::path::Path, mock_uri: &str, mode: &str) {
    std::fs::write(
        cfg_file,
        serde_json::to_string(&json!({
            "providers": [{
                "id": "mock",
                "type": "openaiCompatible",
                "enabled": true,
                "baseUrl": format!("{mock_uri}/v1"),
                "model": "test",
                "apiKey": "k"
            }],
            "proxy": { "hoverContentMode": mode }
        }))
        .expect("json"),
    )
    .expect("write cfg");
}

#[tokio::test]
async fn proxy_e2e_hot_reloads_hover_mode_and_cleans_up_on_did_close() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "热重载悬停译文", 0).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let zed_dir = dir.path().join(".zed");
    std::fs::create_dir_all(&zed_dir).expect("mkdir .zed");
    let cfg_file = zed_dir.join("rstrans.json");
    write_proxy_mode(&cfg_file, &mock_server.uri(), "appendBelow");

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut harness = TestProxyHarness::spawn(cfg);

    // 1. Initialize discovers `<workspace>/.zed/rstrans.json`.
    let init_req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "workspaceFolders": [{ "uri": format!("file://{}", dir.path().display()), "name": "ws" }] }
    });
    harness.send_from_zed(&init_req).await;
    let _ = harness.recv_at_server().await;

    // 2. Switch config to prependAbove and send workspace/didChangeConfiguration.
    write_proxy_mode(&cfg_file, &mock_server.uri(), "prependAbove");
    let dcc = json!({ "jsonrpc": "2.0", "method": "workspace/didChangeConfiguration", "params": { "settings": {} } });
    harness.send_from_zed(&dcc).await;
    let _ = harness.recv_at_server().await;

    // 3. Hover now renders translated text ABOVE original without restarting proxy.
    let hover_req = json!({
        "jsonrpc": "2.0", "id": 2, "method": "textDocument/hover",
        "params": { "textDocument": { "uri": "file:///tmp/live.rs" }, "position": { "line": 0, "character": 0 } }
    });
    harness.send_from_zed(&hover_req).await;
    let _ = harness.recv_at_server().await;

    let hover_resp = json!({
        "jsonrpc": "2.0", "id": 2,
        "result": { "contents": { "kind": "markdown", "value": "Original hover." } }
    });
    harness.send_from_server(&hover_resp).await;
    let zed_hover = harness.recv_at_zed().await;
    let md = zed_hover["result"]["contents"]["value"]
        .as_str()
        .expect("md");
    assert!(
        md.starts_with("热重载悬停译文"),
        "expected prependAbove, got: {md}"
    );
    assert!(
        md.ends_with("Original hover."),
        "expected original below, got: {md}"
    );

    // 4. Publish diagnostic, confirm restoration works, then didClose clears it.
    let range =
        json!({ "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 4 } });
    let diag = json!({
        "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
        "params": { "uri": "file:///tmp/live.rs", "diagnostics": [{ "range": range, "message": "unused import" }] }
    });
    harness.send_from_server(&diag).await;
    let _phase1 = harness.recv_at_zed().await;
    let phase2 = harness.recv_at_zed().await;
    let translated_msg = phase2["params"]["diagnostics"][0]["message"]
        .as_str()
        .expect("p2 msg")
        .to_owned();

    let close = json!({
        "jsonrpc": "2.0", "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": "file:///tmp/live.rs" } }
    });
    harness.send_from_zed(&close).await;
    let _ = harness.recv_at_server().await;

    let ca_after_close = json!({
        "jsonrpc": "2.0", "id": 3, "method": "textDocument/codeAction",
        "params": {
            "textDocument": { "uri": "file:///tmp/live.rs" },
            "range": range,
            "context": { "diagnostics": [{ "range": range, "message": translated_msg }] }
        }
    });
    harness.send_from_zed(&ca_after_close).await;
    let srv_ca = harness.recv_at_server().await;
    assert_eq!(
        srv_ca["params"]["context"]["diagnostics"][0]["message"], translated_msg,
        "after didClose, diagnostic restore entries must be cleared"
    );

    harness.finish().await;
}

#[tokio::test]
async fn proxy_e2e_replace_mode_and_disabled_passthrough() {
    use rstrans_protocol::config::HoverDisplayMode;

    let replace_mock = MockServer::start().await;
    mount_openai_translation(&replace_mock, "替换后的文档说明", 0).await;

    let mut replace_cfg = mock_openai_config(format!("{}/v1", replace_mock.uri()));
    replace_cfg.proxy.hover_content_mode = HoverDisplayMode::Replace;
    let mut replace_harness = TestProxyHarness::spawn(replace_cfg);

    let hover_req = json!({
        "jsonrpc": "2.0", "id": 21, "method": "textDocument/hover",
        "params": { "textDocument": { "uri": "file:///tmp/replace.rs" }, "position": { "line": 0, "character": 0 } }
    });
    replace_harness.send_from_zed(&hover_req).await;
    assert_eq!(replace_harness.recv_at_server().await, hover_req);

    let hover_resp = json!({
        "jsonrpc": "2.0", "id": 21,
        "result": {
            "contents": {
                "kind": "markdown",
                "value": "```rust\nfn demo()\n```\n\n---\n\nOriginal prose sentence."
            }
        }
    });
    replace_harness.send_from_server(&hover_resp).await;
    let patched = replace_harness.recv_at_zed().await;
    let md = patched["result"]["contents"]["value"].as_str().expect("md");
    assert!(
        md.contains("fn demo()") && md.contains("替换后的文档说明"),
        "Replace mode must keep code block and translation: {md}"
    );
    assert!(
        !md.contains("Original prose sentence."),
        "Replace mode must omit original English prose: {md}"
    );
    replace_harness.finish().await;

    let disabled_mock = MockServer::start().await;
    let mut disabled_cfg = mock_openai_config(format!("{}/v1", disabled_mock.uri()));
    disabled_cfg.proxy.translate_hover = false;
    disabled_cfg.proxy.translate_diagnostics = false;
    let mut disabled_harness = TestProxyHarness::spawn(disabled_cfg);

    let req2 = json!({
        "jsonrpc": "2.0", "id": 22, "method": "textDocument/hover",
        "params": { "textDocument": { "uri": "file:///tmp/off.rs" }, "position": { "line": 0, "character": 0 } }
    });
    disabled_harness.send_from_zed(&req2).await;
    assert_eq!(disabled_harness.recv_at_server().await, req2);

    let resp2 = json!({
        "jsonrpc": "2.0", "id": 22,
        "result": { "contents": { "kind": "markdown", "value": "Untouched hover." } }
    });
    disabled_harness.send_from_server(&resp2).await;
    assert_eq!(disabled_harness.recv_at_zed().await, resp2);

    let diag = json!({
        "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": "file:///tmp/off.rs",
            "diagnostics": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }, "message": "raw diag" }]
        }
    });
    disabled_harness.send_from_server(&diag).await;
    assert_eq!(disabled_harness.recv_at_zed().await, diag);
    assert!(
        disabled_mock
            .received_requests()
            .await
            .expect("reqs")
            .is_empty(),
        "disabled proxy must never contact upstream provider"
    );
    disabled_harness.finish().await;
}

#[derive(Clone, Copy)]
enum ToggleState {
    Enabled,
    Disabled,
}

impl ToggleState {
    const fn as_flag(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

fn write_proxy_toggles(
    cfg_file: &std::path::Path,
    mock_uri: &str,
    hover: ToggleState,
    diagnostics: ToggleState,
) {
    std::fs::write(
        cfg_file,
        serde_json::to_string(&json!({
            "providers": [{
                "id": "mock",
                "type": "openaiCompatible",
                "enabled": true,
                "baseUrl": format!("{mock_uri}/v1"),
                "model": "test",
                "apiKey": "k"
            }],
            "proxy": {
                "translateHover": hover.as_flag(),
                "translateDiagnostics": diagnostics.as_flag()
            }
        }))
        .expect("json"),
    )
    .expect("write cfg");
}

#[tokio::test]
async fn proxy_e2e_hover_marked_string_variants_plaintext_and_non_hover_passthrough() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "悬停文档译文", 0).await;

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut harness = TestProxyHarness::spawn(cfg);

    // 1. Plain string MarkedString.
    let req1 = json!({ "jsonrpc": "2.0", "id": 1, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&req1).await;
    assert_eq!(harness.recv_at_server().await, req1);
    harness
        .send_from_server(
            &json!({ "jsonrpc": "2.0", "id": 1, "result": { "contents": "Plain marked string." } }),
        )
        .await;
    let r1 = harness.recv_at_zed().await;
    assert_eq!(r1["result"]["contents"]["kind"], "markdown");
    assert!(
        r1["result"]["contents"]["value"]
            .as_str()
            .expect("v")
            .contains("悬停文档译文")
    );

    // 2. MarkedString array with `{language, value}` + prose.
    let req2 = json!({ "jsonrpc": "2.0", "id": 2, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&req2).await;
    let _ = harness.recv_at_server().await;
    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "contents": [
                    { "language": "rust", "value": "fn compute() -> usize" },
                    "Computes the total size."
                ]
            }
        }))
        .await;
    let r2 = harness.recv_at_zed().await;
    let v2 = r2["result"]["contents"]["value"].as_str().expect("v2");
    assert!(v2.contains("fn compute() -> usize") && v2.contains("悬停文档译文"));

    // 3. MarkupContent with plaintext kind stays plaintext.
    let req3 = json!({ "jsonrpc": "2.0", "id": 3, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&req3).await;
    let _ = harness.recv_at_server().await;
    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": { "contents": { "kind": "plaintext", "value": "Plaintext hover." } }
        }))
        .await;
    let r3 = harness.recv_at_zed().await;
    assert_eq!(r3["result"]["contents"]["kind"], "plaintext");
    assert!(
        r3["result"]["contents"]["value"]
            .as_str()
            .expect("v3")
            .contains("悬停文档译文")
    );

    // 4. Null hover, error hover, and non-hover traffic pass through untouched without calling mock.
    let reqs_before = mock_server.received_requests().await.expect("reqs").len();
    let def_req =
        json!({ "jsonrpc": "2.0", "id": 4, "method": "textDocument/definition", "params": {} });
    harness.send_from_zed(&def_req).await;
    assert_eq!(harness.recv_at_server().await, def_req);
    let def_resp = json!({ "jsonrpc": "2.0", "id": 4, "result": [{ "uri": "file:///tmp/a.rs" }] });
    harness.send_from_server(&def_resp).await;
    assert_eq!(harness.recv_at_zed().await, def_resp);

    let log_notif = json!({ "jsonrpc": "2.0", "method": "window/logMessage", "params": { "type": 3, "message": "ready" } });
    harness.send_from_server(&log_notif).await;
    assert_eq!(harness.recv_at_zed().await, log_notif);

    let req5 = json!({ "jsonrpc": "2.0", "id": 5, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&req5).await;
    let _ = harness.recv_at_server().await;
    let null_resp = json!({ "jsonrpc": "2.0", "id": 5, "result": null });
    harness.send_from_server(&null_resp).await;
    assert_eq!(harness.recv_at_zed().await, null_resp);

    assert_eq!(
        mock_server.received_requests().await.expect("reqs").len(),
        reqs_before,
        "non-hover and null hover must not invoke translation provider"
    );
    harness.finish().await;
}

#[tokio::test]
async fn proxy_e2e_numeric_id_concurrent_hovers_cancel_only_target() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "并发悬停译文", 250).await;

    let mut cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    cfg.proxy.hover_timeout_ms = 2_000;
    let mut harness = TestProxyHarness::spawn(cfg);

    for id in [100, 101] {
        let req =
            json!({ "jsonrpc": "2.0", "id": id, "method": "textDocument/hover", "params": {} });
        harness.send_from_zed(&req).await;
        assert_eq!(harness.recv_at_server().await, req);
    }

    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "id": 100,
            "result": { "contents": { "kind": "markdown", "value": "First hover text." } }
        }))
        .await;
    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "id": 101,
            "result": { "contents": { "kind": "markdown", "value": "Second hover text." } }
        }))
        .await;

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let cancel_100 =
        json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 100 } });
    harness.send_from_zed(&cancel_100).await;
    assert_eq!(harness.recv_at_server().await, cancel_100);

    let first = harness.recv_at_zed().await;
    let second = harness.recv_at_zed().await;
    let (resp_100, resp_101) = if first["id"] == 100 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(resp_100["id"], 100);
    assert_eq!(resp_100["result"]["contents"]["value"], "First hover text.");
    assert_eq!(resp_101["id"], 101);
    let val_101 = resp_101["result"]["contents"]["value"]
        .as_str()
        .expect("v101");
    assert!(
        val_101.contains("并发悬停译文") && val_101.contains("Second hover text."),
        "uncancelled hover 101 must complete with translation: {val_101}"
    );
    harness.finish().await;
}

#[tokio::test]
async fn proxy_e2e_code_action_multiple_diagnostics_selective_restore_and_empty_clear() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": "[\"未使用的导入\", \"缺少分号\"]" } }]
        })))
        .mount(&mock_server)
        .await;

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut harness = TestProxyHarness::spawn(cfg);

    let uri = "file:///tmp/multi_diag.rs";
    let r1 =
        json!({ "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 5 } });
    let r2 =
        json!({ "start": { "line": 4, "character": 2 }, "end": { "line": 4, "character": 8 } });
    let r3 =
        json!({ "start": { "line": 9, "character": 0 }, "end": { "line": 9, "character": 3 } });

    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [
                    { "range": r1, "message": "unused import" },
                    { "range": r2, "message": "expected semicolon" }
                ]
            }
        }))
        .await;

    let p1 = harness.recv_at_zed().await;
    assert_eq!(p1["params"]["diagnostics"][0]["message"], "unused import");
    assert_eq!(
        p1["params"]["diagnostics"][1]["message"],
        "expected semicolon"
    );

    let p2 = harness.recv_at_zed().await;
    let m1 = p2["params"]["diagnostics"][0]["message"]
        .as_str()
        .expect("m1")
        .to_owned();
    let m2 = p2["params"]["diagnostics"][1]["message"]
        .as_str()
        .expect("m2")
        .to_owned();
    assert!(m1.contains("未使用的导入") && m2.contains("缺少分号"));

    // Send codeAction carrying both translated diagnostics plus an unrelated 3rd diagnostic.
    harness
        .send_from_zed(&json!({
            "jsonrpc": "2.0", "id": 30, "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": r1,
                "context": {
                    "diagnostics": [
                        { "range": r1, "message": m1 },
                        { "range": r2, "message": m2 },
                        { "range": r3, "message": "other linter hint" }
                    ]
                }
            }
        }))
        .await;
    let srv_ca = harness.recv_at_server().await;
    assert_eq!(
        srv_ca["params"]["context"]["diagnostics"][0]["message"],
        "unused import"
    );
    assert_eq!(
        srv_ca["params"]["context"]["diagnostics"][1]["message"],
        "expected semicolon"
    );
    assert_eq!(
        srv_ca["params"]["context"]["diagnostics"][2]["message"],
        "other linter hint"
    );

    // Empty diagnostics clear resets restore table so old translated messages stay untouched.
    let clear = json!({
        "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
        "params": { "uri": uri, "diagnostics": [] }
    });
    harness.send_from_server(&clear).await;
    assert_eq!(harness.recv_at_zed().await, clear);

    harness
        .send_from_zed(&json!({
            "jsonrpc": "2.0", "id": 31, "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": r1,
                "context": { "diagnostics": [{ "range": r1, "message": m1 }] }
            }
        }))
        .await;
    let srv_ca2 = harness.recv_at_server().await;
    assert_eq!(
        srv_ca2["params"]["context"]["diagnostics"][0]["message"], m1,
        "after empty diagnostics clear, old restore entries must be dropped"
    );
    harness.finish().await;
}

struct DiagnosticResponder {
    gen1_seen: std::sync::Arc<tokio::sync::Notify>,
    closing_seen: std::sync::Arc<tokio::sync::Notify>,
}

impl wiremock::Respond for DiagnosticResponder {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body = String::from_utf8_lossy(&req.body);
        if body.contains("gen1 msg") {
            self.gen1_seen.notify_one();
            wiremock::ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(220))
                .set_body_json(json!({ "choices": [{ "message": { "content": "过期旧译文" } }] }))
        } else if body.contains("closing msg") {
            self.closing_seen.notify_one();
            wiremock::ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(220))
                .set_body_json(json!({ "choices": [{ "message": { "content": "已关闭旧译文" } }] }))
        } else {
            wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": "最新二代译文" } }]
            }))
        }
    }
}

#[tokio::test]
async fn proxy_e2e_rapid_diagnostics_supersede_and_did_close_drops_stale_phase2() {
    use std::sync::Arc;
    use tokio::sync::Notify;
    use wiremock::Mock;
    use wiremock::matchers::{method, path};

    let gen1_seen = Arc::new(Notify::new());
    let closing_seen = Arc::new(Notify::new());
    let mock_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(DiagnosticResponder {
            gen1_seen: Arc::clone(&gen1_seen),
            closing_seen: Arc::clone(&closing_seen),
        })
        .mount(&mock_server)
        .await;

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut harness = TestProxyHarness::spawn(cfg);
    let range =
        json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 4 } });

    // Case A: Rapid supersede while gen1 is in flight -> gen2 wins, stale gen1 never emitted.
    let uri_a = "file:///tmp/rapid_a.rs";
    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri_a, "diagnostics": [{ "range": range, "message": "gen1 msg" }] }
        }))
        .await;
    assert_eq!(
        harness.recv_at_zed().await["params"]["diagnostics"][0]["message"],
        "gen1 msg"
    );
    gen1_seen.notified().await;

    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri_a, "diagnostics": [{ "range": range, "message": "gen2 msg" }] }
        }))
        .await;
    assert_eq!(
        harness.recv_at_zed().await["params"]["diagnostics"][0]["message"],
        "gen2 msg"
    );
    let gen2_p2 = harness.recv_at_zed().await;
    assert_eq!(
        gen2_p2["params"]["diagnostics"][0]["message"],
        "gen2 msg\n最新二代译文"
    );

    // Case B: Slow publish on uri_b followed by didClose while in flight -> stale phase-2 dropped.
    let uri_b = "file:///tmp/rapid_b.rs";
    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri_b, "diagnostics": [{ "range": range, "message": "closing msg" }] }
        }))
        .await;
    assert_eq!(
        harness.recv_at_zed().await["params"]["diagnostics"][0]["message"],
        "closing msg"
    );
    closing_seen.notified().await;

    let did_close = json!({
        "jsonrpc": "2.0", "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": uri_b } }
    });
    harness.send_from_zed(&did_close).await;
    assert_eq!(harness.recv_at_server().await, did_close);

    // Wait past the 220ms slow delay and send a sentinel frame to prove no stale phase-2 arrived.
    tokio::time::sleep(std::time::Duration::from_millis(280)).await;
    let sentinel = json!({ "jsonrpc": "2.0", "method": "window/logMessage", "params": { "message": "sentinel" } });
    harness.send_from_server(&sentinel).await;
    assert_eq!(
        harness.recv_at_zed().await,
        sentinel,
        "stale phase-2 from superseded gen1 or closed uri_b must never reach Zed"
    );
    harness.finish().await;
}

#[tokio::test]
async fn proxy_e2e_hot_reload_toggles_hover_and_diagnostics_mid_session() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "动态开关译文", 0).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let zed_dir = dir.path().join(".zed");
    std::fs::create_dir_all(&zed_dir).expect("mkdir .zed");
    let cfg_file = zed_dir.join("rstrans.json");
    write_proxy_toggles(
        &cfg_file,
        &mock_server.uri(),
        ToggleState::Enabled,
        ToggleState::Enabled,
    );

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let mut harness = TestProxyHarness::spawn(cfg);

    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "workspaceFolders": [{ "uri": format!("file://{}", dir.path().display()), "name": "ws" }] }
    });
    harness.send_from_zed(&init).await;
    let _ = harness.recv_at_server().await;

    // 1. Toggle both features OFF mid-session via didChangeConfiguration.
    write_proxy_toggles(
        &cfg_file,
        &mock_server.uri(),
        ToggleState::Disabled,
        ToggleState::Disabled,
    );
    let dcc = json!({ "jsonrpc": "2.0", "method": "workspace/didChangeConfiguration", "params": { "settings": {} } });
    harness.send_from_zed(&dcc).await;
    let _ = harness.recv_at_server().await;

    let h_off = json!({ "jsonrpc": "2.0", "id": 10, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&h_off).await;
    let _ = harness.recv_at_server().await;
    let h_off_resp = json!({ "jsonrpc": "2.0", "id": 10, "result": { "contents": { "kind": "markdown", "value": "Off hover." } } });
    harness.send_from_server(&h_off_resp).await;
    assert_eq!(harness.recv_at_zed().await, h_off_resp);

    let range =
        json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 2 } });
    let d_off = json!({
        "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
        "params": { "uri": "file:///tmp/toggle.rs", "diagnostics": [{ "range": range, "message": "off diag" }] }
    });
    harness.send_from_server(&d_off).await;
    assert_eq!(harness.recv_at_zed().await, d_off);
    assert_eq!(
        mock_server.received_requests().await.expect("reqs").len(),
        0,
        "disabled proxy must not contact upstream provider"
    );

    // 2. Toggle both features back ON mid-session and confirm live translation resumes.
    write_proxy_toggles(
        &cfg_file,
        &mock_server.uri(),
        ToggleState::Enabled,
        ToggleState::Enabled,
    );
    harness.send_from_zed(&dcc).await;
    let _ = harness.recv_at_server().await;

    let h_on = json!({ "jsonrpc": "2.0", "id": 11, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&h_on).await;
    let _ = harness.recv_at_server().await;
    harness
        .send_from_server(&json!({ "jsonrpc": "2.0", "id": 11, "result": { "contents": { "kind": "markdown", "value": "Resumed hover." } } }))
        .await;
    let resumed_hover = harness.recv_at_zed().await;
    assert!(
        resumed_hover["result"]["contents"]["value"]
            .as_str()
            .expect("v")
            .contains("动态开关译文")
    );

    harness
        .send_from_server(&json!({
            "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
            "params": { "uri": "file:///tmp/toggle.rs", "diagnostics": [{ "range": range, "message": "resumed diag" }] }
        }))
        .await;
    assert_eq!(
        harness.recv_at_zed().await["params"]["diagnostics"][0]["message"],
        "resumed diag"
    );
    let p2 = harness.recv_at_zed().await;
    assert!(
        p2["params"]["diagnostics"][0]["message"]
            .as_str()
            .expect("p2")
            .contains("动态开关译文")
    );
    harness.finish().await;
}

#[tokio::test]
async fn proxy_e2e_shutdown_exit_direct_exit_and_early_backend_eof() {
    use rstrans_cache::{CacheBackend, TranslationCache};
    use rstrans_engine::TranslationEngine;
    use rstrans_lsp::proxy::intercept::ProxyInterceptor;
    use rstrans_lsp::proxy::{read_lsp_frame, run_proxy_io, write_lsp_frame};
    use rstrans_lsp::store::CacheStoreAdapter;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{BufReader, duplex};

    // A: Clean shutdown + exit sequence.
    let mock_a = MockServer::start().await;
    let mut harness_a = TestProxyHarness::spawn(mock_openai_config(format!("{}/v1", mock_a.uri())));
    let shutdown_req = json!({ "jsonrpc": "2.0", "id": 1, "method": "shutdown", "params": null });
    harness_a.send_from_zed(&shutdown_req).await;
    assert_eq!(harness_a.recv_at_server().await, shutdown_req);
    let shutdown_resp = json!({ "jsonrpc": "2.0", "id": 1, "result": null });
    harness_a.send_from_server(&shutdown_resp).await;
    assert_eq!(harness_a.recv_at_zed().await, shutdown_resp);
    let exit_notif = json!({ "jsonrpc": "2.0", "method": "exit", "params": null });
    harness_a.send_from_zed(&exit_notif).await;
    assert_eq!(harness_a.recv_at_server().await, exit_notif);
    harness_a.finish().await;

    // B: Direct exit without prior shutdown.
    let mock_b = MockServer::start().await;
    let mut harness_b = TestProxyHarness::spawn(mock_openai_config(format!("{}/v1", mock_b.uri())));
    harness_b.send_from_zed(&exit_notif).await;
    assert_eq!(harness_b.recv_at_server().await, exit_notif);
    harness_b.finish().await;

    // C: Backend early EOF while client stdin remains open and a slow hover is in flight.
    let mock_c = MockServer::start().await;
    mount_openai_translation(&mock_c, "不应卡死", 500).await;
    let cfg = mock_openai_config(format!("{}/v1", mock_c.uri()));
    let rt_cfg = cfg.to_runtime_config().expect("rt");
    let cache =
        TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
    let engine =
        TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
    let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));

    let (mut zed_w, proxy_in_r) = duplex(8192);
    let (proxy_out_w, _zed_r) = duplex(8192);
    let (proxy_to_srv_w, srv_in_r) = duplex(8192);
    let (mut srv_w, proxy_from_srv_r) = duplex(8192);
    let proxy_task = tokio::spawn(run_proxy_io(
        proxy_in_r,
        proxy_out_w,
        proxy_to_srv_w,
        proxy_from_srv_r,
        interceptor,
    ));

    let h_req = br#"{"jsonrpc":"2.0","id":9,"method":"textDocument/hover","params":{}}"#;
    write_lsp_frame(&mut zed_w, h_req).await.expect("zed write");
    let mut srv_reader = BufReader::new(srv_in_r);
    assert_eq!(
        read_lsp_frame(&mut srv_reader)
            .await
            .expect("r")
            .expect("f"),
        h_req
    );
    let h_resp = br#"{"jsonrpc":"2.0","id":9,"result":{"contents":{"kind":"markdown","value":"Slow hover."}}}"#;
    write_lsp_frame(&mut srv_w, h_resp)
        .await
        .expect("srv write");
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Backend abruptly exits (EOF) while zed_w is still held open!
    drop(srv_w);

    tokio::time::timeout(Duration::from_millis(400), proxy_task)
        .await
        .expect("proxy must terminate promptly on backend early EOF")
        .expect("join ok")
        .expect("proxy ok");
    drop(zed_w);
}

#[tokio::test]
async fn proxy_e2e_hover_timeout_returns_original_then_second_hover_hits_warmed_cache() {
    use std::time::Duration;

    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "预热缓存后的悬停译文。", 220).await;

    let mut cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    cfg.proxy.hover_timeout_ms = 100;
    let mut harness = TestProxyHarness::spawn(cfg);

    let hover_resp = |id: u64| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "contents": { "kind": "markdown", "value": "Allocates a new vector on the heap." }
            }
        })
    };

    // 1. First hover times out at 100ms -> Zed promptly receives original untranslated markdown.
    let req1 = json!({ "jsonrpc": "2.0", "id": 50, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&req1).await;
    assert_eq!(harness.recv_at_server().await, req1);
    harness.send_from_server(&hover_resp(50)).await;

    let first = harness.recv_at_zed().await;
    assert_eq!(
        first["result"]["contents"]["value"],
        "Allocates a new vector on the heap."
    );

    // Wait for detached background translation to finish warming the shared cache.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 2. Second identical hover hits cache immediately (< 100ms) without hitting upstream again.
    let req2 = json!({ "jsonrpc": "2.0", "id": 51, "method": "textDocument/hover", "params": {} });
    harness.send_from_zed(&req2).await;
    assert_eq!(harness.recv_at_server().await, req2);
    harness.send_from_server(&hover_resp(51)).await;

    let second = harness.recv_at_zed().await;
    let md = second["result"]["contents"]["value"].as_str().expect("md");
    assert!(
        md.contains("预热缓存后的悬停译文。"),
        "second hover must serve warmed translation from cache: {md}"
    );
    assert_eq!(
        mock_server.received_requests().await.expect("reqs").len(),
        1,
        "warmed cache must satisfy second hover without a second upstream request"
    );
    harness.finish().await;
}
