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
