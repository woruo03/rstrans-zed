//! Linux-focused Zed LSP and transparent stdio proxy powered by `RsTrans`.

pub mod config;
pub mod doc;
pub mod features;
pub mod proxy;
pub mod server;
pub mod store;

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use rstrans_cache::{CacheBackend, TranslationCache};
    use rstrans_engine::TranslationEngine;
    use rstrans_protocol::config::{CacheConfig, ProviderConfig, ProviderType};

    use crate::config::{BrowseMode, ZedConfig};
    use crate::store::CacheStoreAdapter;

    pub(crate) fn mock_openai_config(base_url: String) -> ZedConfig {
        let mut cfg = ZedConfig {
            providers: vec![ProviderConfig {
                id: "mock".to_owned(),
                r#type: ProviderType::OpenaiCompatible,
                enabled: true,
                mirror: None,
                base_url: Some(base_url),
                model: Some("test".to_owned()),
                api_key_secret: None,
                api_key_env: None,
                api_key: Some("key".to_owned()),
                rate_limit: None,
                batch: None,
                timeout_ms: Some(5_000),
            }],
            ..ZedConfig::default()
        };
        cfg.hover.enabled = true;
        cfg.browse.mode = BrowseMode::Both;
        cfg
    }

    pub(crate) fn make_test_cache(cfg: CacheConfig) -> TranslationCache {
        TranslationCache::open(CacheBackend::InMemory, cfg).expect("open in-memory test cache")
    }

    pub(crate) fn make_test_engine(base_url: String) -> (ZedConfig, TranslationEngine) {
        let cfg = mock_openai_config(base_url);
        let rt_cfg = cfg.to_runtime_config().expect("valid test runtime config");
        let cache = make_test_cache(rt_cfg.cache.clone());
        let engine = TranslationEngine::new(rt_cfg, Arc::new(CacheStoreAdapter::new(cache)))
            .expect("create test translation engine");
        (cfg, engine)
    }
}
