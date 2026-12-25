//! Shared configuration, geometry, and status DTO contracts for `rstrans`.

pub mod config;
pub mod error;
pub mod types;

#[cfg(test)]
mod tests {
    use crate::config::{
        HoverDisplayMode, NetworkConfig, ProviderConfig, ProviderType, RuntimeConfig,
    };
    use crate::error::ProtocolError;
    use crate::types::{
        CacheStatsResponse, CircuitBreakerStateKind, DocSyncParams, Position, ProviderStatus,
        Range, StatusNotification,
    };
    use serde_json::json;

    const fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn protocol_types_are_send_sync() {
        assert_send_sync::<ProtocolError>();
        assert_send_sync::<RuntimeConfig>();
        assert_send_sync::<ProviderConfig>();
        assert_send_sync::<NetworkConfig>();
        assert_send_sync::<CacheStatsResponse>();
        assert_send_sync::<StatusNotification>();
        assert_send_sync::<DocSyncParams>();
        assert_send_sync::<Position>();
        assert_send_sync::<Range>();
    }

    #[test]
    fn runtime_config_default_has_single_google_provider() {
        let cfg = RuntimeConfig::default();
        assert_eq!(cfg.providers.len(), 1, "one default provider");
        assert_eq!(cfg.providers[0].id, "google", "default provider id");
        assert_eq!(
            cfg.providers[0].r#type,
            ProviderType::Google,
            "default provider type"
        );
        assert!(cfg.providers[0].enabled, "default provider enabled");
        assert_eq!(cfg.languages.source, "auto", "default source language");
        assert_eq!(cfg.languages.target, "en", "default target language");
        assert_eq!(
            cfg.languages.secondary, "zh-CN",
            "default secondary language"
        );
    }

    #[test]
    fn provider_config_debug_redacts_api_key() {
        let mut cfg = ProviderConfig::default_google();
        cfg.api_key = Some("sk-super-secret-value".to_owned());
        let formatted = format!("{cfg:?}");
        assert!(
            !formatted.contains("sk-super-secret-value"),
            "Debug must not leak api_key"
        );
        assert!(
            formatted.contains("[REDACTED]"),
            "Debug must redact api_key"
        );

        cfg.api_key = None;
        let formatted_none = format!("{cfg:?}");
        assert!(
            formatted_none.contains("None"),
            "None api_key shown as None"
        );
        assert!(
            !formatted_none.contains("[REDACTED]"),
            "None api_key must not show [REDACTED]"
        );
    }

    #[test]
    fn network_config_debug_redacts_proxy_credentials() {
        let cfg = NetworkConfig {
            proxy: Some("http://alice:s3cr3t@127.0.0.1:8080".to_owned()),
            timeout_ms: 5_000,
        };
        let formatted = format!("{cfg:?}");
        assert!(
            !formatted.contains("s3cr3t") && !formatted.contains("alice"),
            "Debug must not leak proxy credentials: {formatted}"
        );
        assert!(
            formatted.contains("http://[REDACTED]@127.0.0.1:8080"),
            "Debug must keep scheme and host: {formatted}"
        );

        let plain = NetworkConfig {
            proxy: Some("socks5://127.0.0.1:1080".to_owned()),
            timeout_ms: 5_000,
        };
        assert!(
            format!("{plain:?}").contains("socks5://127.0.0.1:1080"),
            "proxy URL without credentials preserved"
        );

        let bare_creds = NetworkConfig {
            proxy: Some("user:pass@host:8080".to_owned()),
            timeout_ms: 5_000,
        };
        assert!(
            !format!("{bare_creds:?}").contains("pass"),
            "schemeless proxy with @ must redact credentials"
        );

        for raw in [
            "http://alice:p/ss@127.0.0.1:8080",
            "http://alice:p?ss@127.0.0.1:8080",
            "http://alice:p#ss@127.0.0.1:8080",
        ] {
            let cfg = NetworkConfig {
                proxy: Some(raw.to_owned()),
                timeout_ms: 5_000,
            };
            let formatted = format!("{cfg:?}");
            assert!(
                !formatted.contains("alice")
                    && !formatted.contains("p/ss")
                    && !formatted.contains("p?ss")
                    && !formatted.contains("p#ss"),
                "Debug must redact unencoded /, ?, # passwords: {formatted}"
            );
            assert!(
                formatted.contains("http://[REDACTED]@127.0.0.1:8080"),
                "Debug must preserve host after @: {formatted}"
            );
        }
    }

    #[test]
    fn key_types_round_trip_json_camel_case() {
        let cfg_json = json!({
            "providers": [{
                "id": "llm",
                "type": "openaiCompatible",
                "baseUrl": "https://example.com/v1",
                "model": "gpt-4o-mini",
                "apiKeyEnv": "OPENAI_API_KEY"
            }],
            "unknownLegacyField": { "enabled": true }
        });
        let cfg: RuntimeConfig = serde_json::from_value(cfg_json).expect("deserialize config");
        assert_eq!(
            cfg.providers[0].r#type,
            ProviderType::OpenaiCompatible,
            "provider type decoded"
        );
        assert!(cfg.providers[0].enabled, "provider enabled defaults true");

        let reencoded = serde_json::to_string(&cfg).expect("serialize config");
        let decoded: RuntimeConfig = serde_json::from_str(&reencoded).expect("re-deserialize");
        assert_eq!(decoded, cfg, "RuntimeConfig round-trips");
    }

    #[test]
    fn optional_config_and_status_fields_are_omitted_when_none() {
        let provider = serde_json::to_value(ProviderConfig::default_google())
            .expect("serialize ProviderConfig");
        let obj = provider.as_object().expect("provider object");
        for key in [
            "mirror",
            "baseUrl",
            "model",
            "apiKeyEnv",
            "apiKey",
            "rateLimit",
            "batch",
            "timeoutMs",
        ] {
            assert!(!obj.contains_key(key), "None field {key} must be omitted");
        }

        let network = serde_json::to_value(NetworkConfig::default()).expect("serialize network");
        assert!(
            network.as_object().expect("network object").get("proxy")
                == Some(&serde_json::Value::Null),
            "NetworkConfig.proxy preserves explicit null"
        );

        let status = serde_json::to_value(StatusNotification {
            providers: vec![ProviderStatus {
                id: "google2".to_owned(),
                r#type: ProviderType::Google2,
                enabled: true,
                state: CircuitBreakerStateKind::Closed,
                retry_after_secs: None,
                consecutive_failures: 0,
                consecutive_trips: 0,
                last_error: None,
            }],
            all_cooling: false,
            next_retry_after_secs: None,
            active_provider_id: None,
            summary: None,
        })
        .expect("serialize StatusNotification");
        let status_obj = status.as_object().expect("status");
        assert!(
            !status_obj.contains_key("nextRetryAfterSecs"),
            "nextRetryAfterSecs omitted"
        );
        assert!(
            !status_obj.contains_key("activeProviderId"),
            "activeProviderId omitted"
        );
        assert!(!status_obj.contains_key("summary"), "summary omitted");
        let p_obj = status["providers"][0].as_object().expect("provider status");
        assert!(
            !p_obj.contains_key("retryAfterSecs"),
            "retryAfterSecs omitted"
        );
        assert!(!p_obj.contains_key("lastError"), "lastError omitted");
    }

    #[test]
    fn provider_config_requires_id_and_type() {
        assert!(
            serde_json::from_str::<ProviderConfig>("{}").is_err(),
            "empty object must not default to google"
        );
        assert!(
            serde_json::from_str::<ProviderConfig>(r#"{"id":"x"}"#).is_err(),
            "missing type must fail deserialization"
        );
        let minimal: ProviderConfig =
            serde_json::from_str(r#"{"id":"x","type":"google2"}"#).expect("id+type valid");
        assert!(minimal.enabled, "enabled defaults to true");
    }

    #[test]
    fn provider_type_google_serde() {
        let canonical: ProviderType =
            serde_json::from_str(r#""google""#).expect("google deserializes");
        assert_eq!(
            canonical,
            ProviderType::Google,
            "canonical name maps to Google"
        );

        let serialized = serde_json::to_string(&ProviderType::Google).expect("serialize Google");
        assert_eq!(
            serialized, r#""google""#,
            "ProviderType::Google serializes as \"google\""
        );
    }

    #[test]
    fn hover_display_mode_supports_prepend_above_and_rejects_original_only() {
        let prepend: HoverDisplayMode =
            serde_json::from_str(r#""prependAbove""#).expect("prependAbove deserializes");
        assert_eq!(
            prepend,
            HoverDisplayMode::PrependAbove,
            "prependAbove variant matches"
        );
        assert_eq!(
            serde_json::to_string(&prepend).expect("serialize prependAbove"),
            r#""prependAbove""#,
            "prependAbove serializes camelCase"
        );

        assert!(
            serde_json::from_str::<HoverDisplayMode>(r#""originalOnly""#).is_err(),
            "removed originalOnly mode must be rejected"
        );
    }

    #[test]
    fn position_ordering_and_protocol_error_traits() {
        let p1 = Position {
            line: 0,
            character: 5,
        };
        let p2 = Position {
            line: 1,
            character: 0,
        };
        let p3 = Position {
            line: 1,
            character: 3,
        };
        assert!(p1 < p2 && p2 < p3, "Position must order lexicographically");
        let mut sorted = vec![p3, p1, p2];
        sorted.sort();
        assert_eq!(sorted, vec![p1, p2, p3]);

        let err = ProtocolError::InvalidConfig("bad".to_owned());
        let cloned = err.clone();
        assert_eq!(err, cloned, "ProtocolError must implement Clone + Eq");
        assert!(
            err.to_string().contains("bad"),
            "Display should preserve message: {err}"
        );
    }
}
