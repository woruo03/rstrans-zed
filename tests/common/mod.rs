//! Shared test fixtures and mock-server helpers for integration E2E tests.

use std::time::Duration;

use rstrans_lsp::config::{BrowseMode, ZedConfig};
use rstrans_protocol::config::{ProviderConfig, ProviderType};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub fn mock_openai_config(base_url: String) -> ZedConfig {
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

pub async fn mount_openai_translation(server: &MockServer, translated: &str, delay_ms: u64) {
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
