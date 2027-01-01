//! Reusable duplex-stream harness wrapping `run_proxy_io` for proxy E2E tests.

use std::sync::Arc;
use std::time::Duration;

use rstrans_cache::{CacheBackend, TranslationCache};
use rstrans_engine::TranslationEngine;
use rstrans_lsp::config::ZedConfig;
use rstrans_lsp::proxy::intercept::ProxyInterceptor;
use rstrans_lsp::proxy::{read_lsp_frame, run_proxy_io, write_lsp_frame};
use rstrans_lsp::store::CacheStoreAdapter;
use serde_json::Value;
use tokio::io::{BufReader, DuplexStream, duplex};
use tokio::task::JoinHandle;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct TestProxyHarness {
    zed_w: DuplexStream,
    zed_r: BufReader<DuplexStream>,
    srv_w: Option<DuplexStream>,
    srv_r: BufReader<DuplexStream>,
    proxy_task: JoinHandle<anyhow::Result<()>>,
}

impl TestProxyHarness {
    pub(crate) fn spawn(cfg: ZedConfig) -> Self {
        let rt_cfg = cfg.to_runtime_config().expect("runtime cfg");
        let cache =
            TranslationCache::open(CacheBackend::InMemory, rt_cfg.cache.clone()).expect("cache");
        let engine = TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache)));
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
            srv_w: Some(srv_w),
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
        write_lsp_frame(
            self.srv_w.as_mut().expect("server writer open"),
            &serde_json::to_vec(msg).expect("ser"),
        )
        .await
        .expect("write server frame");
    }

    pub(crate) fn drop_server_writer(&mut self) {
        self.srv_w.take();
    }

    pub(crate) async fn recv_at_zed(&mut self) -> Value {
        let raw = tokio::time::timeout(IO_TIMEOUT, read_lsp_frame(&mut self.zed_r))
            .await
            .expect("timed out waiting for frame at zed")
            .expect("read zed frame")
            .expect("some zed frame");
        serde_json::from_slice(&raw).expect("parse zed frame")
    }

    pub(crate) async fn recv_at_server(&mut self) -> Value {
        let raw = tokio::time::timeout(IO_TIMEOUT, read_lsp_frame(&mut self.srv_r))
            .await
            .expect("timed out waiting for frame at server")
            .expect("read server frame")
            .expect("some server frame");
        serde_json::from_slice(&raw).expect("parse server frame")
    }

    pub(crate) async fn wait_for_proxy_exit(self, timeout: Duration) {
        let Self {
            zed_w,
            srv_w,
            proxy_task,
            ..
        } = self;
        tokio::time::timeout(timeout, proxy_task)
            .await
            .expect("timed out waiting for proxy exit")
            .expect("proxy task join")
            .expect("proxy task ok");
        drop(srv_w);
        drop(zed_w);
    }

    pub(crate) async fn finish(self) {
        drop(self.zed_w);
        drop(self.srv_w);
        tokio::time::timeout(IO_TIMEOUT, self.proxy_task)
            .await
            .expect("timed out waiting for proxy shutdown")
            .expect("proxy task join")
            .expect("proxy task ok");
    }
}
