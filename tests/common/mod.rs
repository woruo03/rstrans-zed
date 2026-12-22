//! Shared test fixtures and mock-server helpers for integration E2E tests.

use std::sync::Arc;
use std::time::Duration;

use rstrans_cache::{CacheBackend, TranslationCache};
use rstrans_engine::TranslationEngine;
use rstrans_lsp::config::{BrowseMode, ZedConfig};
use rstrans_lsp::proxy::intercept::ProxyInterceptor;
use rstrans_lsp::proxy::{read_lsp_frame, run_proxy_io, write_lsp_frame};
use rstrans_lsp::store::CacheStoreAdapter;
use rstrans_protocol::config::{ProviderConfig, ProviderType};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, duplex};
use tokio::task::JoinHandle;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub(crate) fn mock_openai_config(base_url: String) -> ZedConfig {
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

pub(crate) async fn mount_openai_translation(server: &MockServer, translated: &str, delay_ms: u64) {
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

/// Reusable duplex-stream harness wrapping `run_proxy_io` for clean, concise E2E tests.
#[expect(
    clippy::allow_attributes,
    reason = "shared test harness is compiled into multiple integration test binaries"
)]
#[allow(
    dead_code,
    reason = "shared test harness helpers used across integration test crates"
)]
pub(crate) struct TestProxyHarness {
    pub(crate) zed_w: DuplexStream,
    pub(crate) zed_r: BufReader<DuplexStream>,
    pub(crate) srv_w: DuplexStream,
    pub(crate) srv_r: BufReader<DuplexStream>,
    pub(crate) proxy_task: JoinHandle<anyhow::Result<()>>,
}

#[expect(
    clippy::allow_attributes,
    reason = "shared test harness is compiled into multiple integration test binaries"
)]
#[allow(
    dead_code,
    reason = "shared test harness helpers used across integration test crates"
)]
impl TestProxyHarness {
    pub(crate) fn spawn(cfg: ZedConfig) -> Self {
        let rt_cfg = cfg.to_runtime_config().expect("runtime cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine =
            TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache))).expect("eng");
        let interceptor = Arc::new(ProxyInterceptor::new(engine, cfg));

        let (zed_w, proxy_in_r) = duplex(16 * 1024);
        let (proxy_out_w, zed_side_r) = duplex(16 * 1024);
        let (proxy_to_srv_w, srv_in_r) = duplex(16 * 1024);
        let (srv_w, proxy_from_srv_r) = duplex(16 * 1024);

        let proxy_task = tokio::spawn(run_proxy_io(
            proxy_in_r,
            proxy_out_w,
            proxy_to_srv_w,
            proxy_from_srv_r,
            interceptor,
        ));

        Self {
            zed_w,
            zed_r: BufReader::new(zed_side_r),
            srv_w,
            srv_r: BufReader::new(srv_in_r),
            proxy_task,
        }
    }

    pub(crate) async fn send_from_zed(&mut self, msg: &Value) {
        write_lsp_frame(&mut self.zed_w, &serde_json::to_vec(msg).expect("ser"))
            .await
            .expect("write zed frame");
    }

    pub(crate) async fn send_from_server(&mut self, msg: &Value) {
        write_lsp_frame(&mut self.srv_w, &serde_json::to_vec(msg).expect("ser"))
            .await
            .expect("write server frame");
    }

    pub(crate) async fn recv_at_zed(&mut self) -> Value {
        let raw = read_lsp_frame(&mut self.zed_r)
            .await
            .expect("read zed frame")
            .expect("some zed frame");
        serde_json::from_slice(&raw).expect("parse zed frame")
    }

    pub(crate) async fn recv_at_server(&mut self) -> Value {
        let raw = read_lsp_frame(&mut self.srv_r)
            .await
            .expect("read server frame")
            .expect("some server frame");
        serde_json::from_slice(&raw).expect("parse server frame")
    }

    pub(crate) async fn finish(self) {
        drop(self.zed_w);
        drop(self.srv_w);
        self.proxy_task
            .await
            .expect("proxy task join")
            .expect("proxy task ok");
    }
}
