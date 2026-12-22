//! End-to-end tests for `rstrans-lsp proxy` over real LSP JSON-RPC stdio frames.

mod common;

use std::sync::Arc;

use rstrans_cache::{CacheBackend, TranslationCache};
use rstrans_engine::TranslationEngine;
use rstrans_lsp::proxy::intercept::ProxyInterceptor;
use rstrans_lsp::proxy::{read_lsp_frame, run_proxy_io, write_lsp_frame};
use rstrans_lsp::store::CacheStoreAdapter;
use serde_json::{Value, json};
use tokio::io::{BufReader, duplex};
use wiremock::MockServer;

use common::{mock_openai_config, mount_openai_translation};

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

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn proxy_e2e_hot_reloads_hover_mode_and_cleans_up_on_did_close() {
    let mock_server = MockServer::start().await;
    mount_openai_translation(&mock_server, "热重载悬停译文", 0).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let zed_dir = dir.path().join(".zed");
    std::fs::create_dir_all(&zed_dir).expect("mkdir .zed");
    let cfg_file = zed_dir.join("rstrans.json");
    let write_mode = |mode: &str| {
        std::fs::write(
            &cfg_file,
            serde_json::to_string(&json!({
                "providers": [{
                    "id": "mock",
                    "type": "openaiCompatible",
                    "enabled": true,
                    "baseUrl": format!("{}/v1", mock_server.uri()),
                    "model": "test",
                    "apiKey": "k"
                }],
                "proxy": { "hoverContentMode": mode }
            }))
            .expect("json"),
        )
        .expect("write cfg");
    };
    write_mode("appendBelow");

    let cfg = mock_openai_config(format!("{}/v1", mock_server.uri()));
    let runtime_cfg = cfg.to_runtime_config().expect("runtime cfg");
    let cache =
        TranslationCache::open(CacheBackend::InMemory, runtime_cfg.cache.clone()).expect("cache");
    let engine =
        TranslationEngine::new(runtime_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
    let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));
    let interceptor_obs = Arc::clone(&interceptor);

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

    // 1. Initialize discovers `<workspace>/.zed/rstrans.json`
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "workspaceFolders": [{ "uri": format!("file://{}", dir.path().display()), "name": "ws" }]
        }
    });
    write_lsp_frame(
        &mut zed_side_w,
        &serde_json::to_vec(&init_req).expect("ser"),
    )
    .await
    .expect("write init");
    let _ = read_lsp_frame(&mut srv_reader)
        .await
        .expect("r")
        .expect("f");

    // 2. Switch config to prependAbove and send workspace/didChangeConfiguration
    write_mode("prependAbove");
    let dcc = json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeConfiguration",
        "params": { "settings": {} }
    });
    write_lsp_frame(&mut zed_side_w, &serde_json::to_vec(&dcc).expect("ser"))
        .await
        .expect("write dcc");
    let _ = read_lsp_frame(&mut srv_reader)
        .await
        .expect("r")
        .expect("f");

    // 3. Hover now renders translated text ABOVE original without restarting proxy
    let hover_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "textDocument/hover",
        "params": { "textDocument": { "uri": "file:///tmp/live.rs" }, "position": { "line": 0, "character": 0 } }
    });
    write_lsp_frame(
        &mut zed_side_w,
        &serde_json::to_vec(&hover_req).expect("ser"),
    )
    .await
    .expect("write hover");
    let _ = read_lsp_frame(&mut srv_reader)
        .await
        .expect("r")
        .expect("f");

    let hover_resp = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": { "contents": { "kind": "markdown", "value": "Original hover." } }
    });
    write_lsp_frame(
        &mut srv_out_w,
        &serde_json::to_vec(&hover_resp).expect("ser"),
    )
    .await
    .expect("write hover resp");
    let zed_hover: Value = serde_json::from_slice(
        &read_lsp_frame(&mut zed_reader)
            .await
            .expect("r")
            .expect("f"),
    )
    .expect("json");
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

    // 4. didClose cleans up diagnostic tracking maps for that URI
    interceptor_obs
        .diag_generations
        .insert("file:///tmp/live.rs".to_owned(), 3);
    let close = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": "file:///tmp/live.rs" } }
    });
    write_lsp_frame(&mut zed_side_w, &serde_json::to_vec(&close).expect("ser"))
        .await
        .expect("write close");
    let _ = read_lsp_frame(&mut srv_reader)
        .await
        .expect("r")
        .expect("f");
    assert!(
        !interceptor_obs
            .diag_generations
            .contains_key("file:///tmp/live.rs")
    );

    drop(zed_side_w);
    drop(srv_out_w);
    let _ = proxy_task.await;
}
