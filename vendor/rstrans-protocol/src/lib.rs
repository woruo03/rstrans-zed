//! Shared JSON-RPC protocol, configuration, and DTO contracts for `rstrans`.

pub mod config;
pub mod error;
pub mod rpc;
pub mod types;

pub use config::{
    BatchConfig, BrowseConfig, CacheConfig, CircuitBreakerConfig, EditAssistConfig, ExtractConfig,
    GlossaryConfig, HoverConfig, HoverDisplayMode, LanguagesConfig, LogLevel, LoggingConfig,
    MarkdownConfig, MarkdownViewMode, NamingStyle, NetworkConfig, ProviderConfig, ProviderType,
    RateLimitConfig, RuntimeConfig, SidebarConfig,
};
pub use error::{
    ALL_PROVIDERS_RATE_LIMITED, DOCUMENT_NOT_SYNCED, INTERNAL_ERROR, INVALID_CONFIG,
    INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, PROVIDER_ERROR, ProtocolError,
    REQUEST_CANCELLED,
};
pub use rpc::{
    CancelParams, IncomingMessage, JSONRPC_VERSION, RequestId, RpcError, RpcNotification,
    RpcRequest, RpcResponse, methods,
};
pub use types::{
    CacheStatsResponse, CircuitBreakerStateKind, ConfigUpdateParams, ConfigUpdateResponse,
    DocCloseParams, DocSyncParams, HistoryEntry, HistoryListRequest, HistoryListResponse,
    HoverRequest, HoverResponse, HoverTargetKind, LogNotification, MarkdownBlockPatch,
    MarkdownRenderRequest, MarkdownRenderResponse, PingResponse, Position, ProviderStatus,
    ProviderTestResponse, ProviderTestResult, Range, RenderedComment, RenderedCommentLine,
    ReplaceRequest, ReplaceResponse, StatusNotification, TextTranslateRequest,
    TextTranslateResponse, VarNameCandidate, VarNameRequest, VarNameResponse, ViewportRequest,
    ViewportResponse,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn protocol_types_are_send_sync() {
        assert_send_sync::<ProtocolError>();
        assert_send_sync::<RequestId>();
        assert_send_sync::<RpcRequest>();
        assert_send_sync::<RpcResponse>();
        assert_send_sync::<RpcNotification>();
        assert_send_sync::<IncomingMessage>();
        assert_send_sync::<RuntimeConfig>();
        assert_send_sync::<ProviderConfig>();
        assert_send_sync::<HoverRequest>();
        assert_send_sync::<HoverResponse>();
        assert_send_sync::<ViewportRequest>();
        assert_send_sync::<ViewportResponse>();
        assert_send_sync::<ReplaceRequest>();
        assert_send_sync::<ReplaceResponse>();
        assert_send_sync::<VarNameRequest>();
        assert_send_sync::<VarNameResponse>();
        assert_send_sync::<TextTranslateRequest>();
        assert_send_sync::<TextTranslateResponse>();
        assert_send_sync::<MarkdownRenderRequest>();
        assert_send_sync::<MarkdownRenderResponse>();
        assert_send_sync::<CacheStatsResponse>();
        assert_send_sync::<HistoryListRequest>();
        assert_send_sync::<HistoryListResponse>();
        assert_send_sync::<StatusNotification>();
        assert_send_sync::<ProviderTestResponse>();
        assert_send_sync::<LogNotification>();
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
        assert_eq!(
            cfg.edit_assist.var_name_styles.len(),
            5,
            "five default naming styles"
        );
        assert_eq!(
            NamingStyle::default_styles().as_slice(),
            &NamingStyle::ALL,
            "NamingStyle::ALL matches default_styles"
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
    fn naming_style_serde_exact_names() {
        let cases = [
            (NamingStyle::CamelCase, "\"camelCase\""),
            (NamingStyle::PascalCase, "\"PascalCase\""),
            (NamingStyle::SnakeCase, "\"snake_case\""),
            (NamingStyle::ScreamingSnakeCase, "\"SCREAMING_SNAKE_CASE\""),
            (NamingStyle::KebabCase, "\"kebab-case\""),
        ];

        for (style, expected) in cases {
            let encoded = serde_json::to_string(&style).expect("serialize NamingStyle");
            assert_eq!(encoded, expected, "serialized NamingStyle must match");
            let decoded: NamingStyle =
                serde_json::from_str(expected).expect("deserialize NamingStyle");
            assert_eq!(decoded, style, "deserialized NamingStyle must match");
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
            "hover": {
                "enabled": true,
                "contentMode": "appendBelow"
            }
        });
        let cfg: RuntimeConfig = serde_json::from_value(cfg_json).expect("deserialize config");
        assert_eq!(
            cfg.providers[0].r#type,
            ProviderType::OpenaiCompatible,
            "provider type decoded"
        );
        assert!(cfg.providers[0].enabled, "provider enabled defaults true");
        assert_eq!(
            cfg.hover.content_mode,
            HoverDisplayMode::AppendBelow,
            "hover contentMode decoded"
        );
        assert!(
            cfg.hover.translate_comments,
            "translate_comments defaults true"
        );

        let reencoded = serde_json::to_string(&cfg).expect("serialize config");
        let decoded: RuntimeConfig = serde_json::from_str(&reencoded).expect("re-deserialize");
        assert_eq!(decoded, cfg, "RuntimeConfig round-trips");

        let response = RpcResponse::try_ok(
            RequestId::Number(1),
            &PingResponse {
                version: "0.1.0".to_owned(),
                uptime_secs: 12,
            },
        )
        .expect("build RpcResponse");
        let resp_value = serde_json::to_value(&response).expect("serialize RpcResponse");
        assert!(resp_value.get("error").is_none(), "error omitted on ok");
        assert_eq!(
            resp_value["result"]["uptimeSecs"], 12,
            "camelCase uptimeSecs"
        );
        let resp_decoded: RpcResponse =
            serde_json::from_value(resp_value).expect("deserialize RpcResponse");
        assert_eq!(resp_decoded, response, "RpcResponse round-trips");

        let hover_resp = HoverResponse {
            target_kind: HoverTargetKind::StringLiteral,
            range: Some(Range {
                start: Position {
                    line: 1,
                    character: 2,
                },
                end: Position {
                    line: 1,
                    character: 10,
                },
            }),
            original_text: "hello".to_owned(),
            translated_text: "你好".to_owned(),
            display_mode: HoverDisplayMode::Replace,
            provider_id: "google2".to_owned(),
            from_cache: true,
            replacement_text: None,
            skipped: false,
        };
        let encoded_hover = serde_json::to_string(&hover_resp).expect("serialize HoverResponse");
        assert!(
            encoded_hover.contains("\"targetKind\":\"stringLiteral\""),
            "targetKind camelCase"
        );
        let decoded_hover: HoverResponse =
            serde_json::from_str(&encoded_hover).expect("deserialize HoverResponse");
        assert_eq!(decoded_hover, hover_resp, "HoverResponse round-trips");
    }

    #[test]
    fn optional_config_and_hover_fields_are_omitted_when_none() {
        let provider = serde_json::to_value(ProviderConfig::default_google())
            .expect("serialize ProviderConfig");
        let obj = provider.as_object().expect("provider object");
        for key in [
            "mirror",
            "baseUrl",
            "model",
            "apiKeySecret",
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

        let hover = serde_json::to_value(HoverResponse {
            target_kind: HoverTargetKind::Comment,
            range: None,
            original_text: String::new(),
            translated_text: String::new(),
            display_mode: HoverDisplayMode::Replace,
            provider_id: "skip".to_owned(),
            from_cache: false,
            replacement_text: None,
            skipped: true,
        })
        .expect("serialize HoverResponse");
        assert!(
            !hover.as_object().expect("hover").contains_key("range"),
            "range omitted"
        );
        assert!(
            !hover
                .as_object()
                .expect("hover")
                .contains_key("replacementText"),
            "replacementText omitted"
        );
    }

    #[test]
    fn optional_status_viewport_and_probe_fields_are_omitted_when_none() {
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

        let vp = serde_json::to_value(ViewportResponse {
            comments: Vec::new(),
            skipped_target_lang: 0,
            cache_hits: 0,
            network_translated: 0,
            all_providers_cooling: false,
            next_retry_after_secs: None,
        })
        .expect("serialize ViewportResponse");
        assert!(
            !vp.as_object()
                .expect("vp")
                .contains_key("nextRetryAfterSecs"),
            "ViewportResponse.nextRetryAfterSecs omitted"
        );

        let probe = serde_json::to_value(ProviderTestResult {
            id: "google2".to_owned(),
            ok: true,
            latency_ms: 10,
            sample_translation: None,
            error: None,
        })
        .expect("serialize ProviderTestResult");
        assert!(
            !probe
                .as_object()
                .expect("probe")
                .contains_key("sampleTranslation"),
            "sampleTranslation omitted"
        );
        assert!(
            !probe.as_object().expect("probe").contains_key("error"),
            "error omitted"
        );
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
}
