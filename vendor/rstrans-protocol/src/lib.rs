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
        assert_eq!(cfg.providers.len(), 1);
        assert_eq!(cfg.providers[0].id, "google");
        assert_eq!(cfg.providers[0].r#type, ProviderType::Google);
        assert!(cfg.providers[0].enabled);
        assert_eq!(cfg.languages.source, "auto");
        assert_eq!(cfg.languages.target, "en");
        assert_eq!(cfg.languages.secondary, "zh-CN");
        assert_eq!(cfg.edit_assist.var_name_styles.len(), 5);
    }

    #[test]
    fn provider_config_debug_redacts_api_key() {
        let mut cfg = ProviderConfig::default_google();
        cfg.api_key = Some("sk-super-secret-value".to_owned());
        let formatted = format!("{cfg:?}");
        assert!(!formatted.contains("sk-super-secret-value"));
        assert!(formatted.contains("[REDACTED]"));

        cfg.api_key = None;
        let formatted_none = format!("{cfg:?}");
        assert!(formatted_none.contains("None"));
        assert!(!formatted_none.contains("[REDACTED]"));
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
            let encoded = serde_json::to_string(&style).unwrap();
            assert_eq!(encoded, expected);
            let decoded: NamingStyle = serde_json::from_str(expected).unwrap();
            assert_eq!(decoded, style);
        }
    }

    #[test]
    fn rpc_request_and_notification_parse_line() {
        let req_line = r#"{"jsonrpc":"2.0","id":42,"method":"system/ping","params":{}}"#;
        match IncomingMessage::parse_line(req_line).unwrap() {
            IncomingMessage::Request(req) => {
                assert_eq!(req.id, RequestId::Number(42));
                assert_eq!(req.id.to_string(), "42");
                assert_eq!(req.method, methods::SYSTEM_PING);
            }
            IncomingMessage::Notification(_) => panic!("expected request"),
        }

        let str_id_line =
            r#"{"jsonrpc":"2.0","id":"abc","method":"doc/close","params":{"uri":"file:///a.rs"}}"#;
        match IncomingMessage::parse_line(str_id_line).unwrap() {
            IncomingMessage::Request(req) => {
                assert_eq!(req.id, RequestId::String("abc".to_owned()));
                assert_eq!(req.id.to_string(), "abc");
            }
            IncomingMessage::Notification(_) => panic!("expected request"),
        }

        let notif_line = r#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":7}}"#;
        match IncomingMessage::parse_line(notif_line).unwrap() {
            IncomingMessage::Notification(notif) => {
                assert_eq!(notif.method, methods::CANCEL_REQUEST);
                let params: CancelParams = serde_json::from_value(notif.params).unwrap();
                assert_eq!(params.id, RequestId::Number(7));
            }
            IncomingMessage::Request(_) => panic!("expected notification"),
        }

        let bad_version = r#"{"jsonrpc":"1.0","id":1,"method":"system/ping"}"#;
        assert!(matches!(
            IncomingMessage::parse_line(bad_version),
            Err(ProtocolError::InvalidVersion { .. })
        ));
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
        let cfg: RuntimeConfig = serde_json::from_value(cfg_json).unwrap();
        assert_eq!(cfg.providers[0].r#type, ProviderType::OpenaiCompatible);
        assert!(cfg.providers[0].enabled);
        assert_eq!(cfg.hover.content_mode, HoverDisplayMode::AppendBelow);
        assert!(cfg.hover.translate_comments);

        let reencoded = serde_json::to_string(&cfg).unwrap();
        let decoded: RuntimeConfig = serde_json::from_str(&reencoded).unwrap();
        assert_eq!(decoded, cfg);

        let response = RpcResponse::try_ok(
            RequestId::Number(1),
            &PingResponse {
                version: "0.1.0".to_owned(),
                uptime_secs: 12,
            },
        )
        .unwrap();
        let resp_value = serde_json::to_value(&response).unwrap();
        assert!(resp_value.get("error").is_none());
        assert_eq!(resp_value["result"]["uptimeSecs"], 12);
        let resp_decoded: RpcResponse = serde_json::from_value(resp_value).unwrap();
        assert_eq!(resp_decoded, response);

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
        let encoded_hover = serde_json::to_string(&hover_resp).unwrap();
        assert!(encoded_hover.contains("\"targetKind\":\"stringLiteral\""));
        let decoded_hover: HoverResponse = serde_json::from_str(&encoded_hover).unwrap();
        assert_eq!(decoded_hover, hover_resp);
    }

    #[test]
    fn incoming_message_rejects_null_and_non_integer_ids() {
        let null_id = r#"{"jsonrpc":"2.0","id":null,"method":"system/ping"}"#;
        assert!(
            matches!(
                IncomingMessage::parse_line(null_id),
                Err(ProtocolError::InvalidMessage(_))
            ),
            "id:null must be rejected as InvalidMessage"
        );

        let float_id = r#"{"jsonrpc":"2.0","id":1.5,"method":"system/ping"}"#;
        assert!(
            matches!(
                IncomingMessage::parse_line(float_id),
                Err(ProtocolError::InvalidMessage(_))
            ),
            "float id must be rejected as InvalidMessage"
        );

        let overflow_id = r#"{"jsonrpc":"2.0","id":18446744073709551615,"method":"system/ping"}"#;
        assert!(
            matches!(
                IncomingMessage::parse_line(overflow_id),
                Err(ProtocolError::InvalidMessage(_))
            ),
            "u64 > i64::MAX id must be rejected as InvalidMessage"
        );

        let bad_syntax = r#"{"jsonrpc":"2.0", invalid"#;
        assert!(
            matches!(
                IncomingMessage::parse_line(bad_syntax),
                Err(ProtocolError::InvalidJson(_))
            ),
            "malformed JSON must return InvalidJson"
        );
    }

    #[test]
    fn rpc_response_enforces_result_error_exclusivity() {
        let null_result = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let parsed: RpcResponse =
            serde_json::from_str(null_result).expect("explicit null result is valid JSON-RPC 2.0");
        assert_eq!(
            parsed.result,
            Some(serde_json::Value::Null),
            "null result preserved"
        );
        assert!(parsed.error.is_none(), "error must be None");

        let both = r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32600,"message":"x"}}"#;
        assert!(
            serde_json::from_str::<RpcResponse>(both).is_err(),
            "response with both result and error must fail"
        );

        let neither = r#"{"jsonrpc":"2.0","id":1}"#;
        assert!(
            serde_json::from_str::<RpcResponse>(neither).is_err(),
            "response with neither result nor error must fail"
        );

        let null_error = r#"{"jsonrpc":"2.0","id":1,"result":{},"error":null}"#;
        assert!(
            serde_json::from_str::<RpcResponse>(null_error).is_err(),
            "response with explicit null error must fail"
        );

        let bad_version = r#"{"jsonrpc":"1.0","id":1,"result":{}}"#;
        assert!(
            serde_json::from_str::<RpcResponse>(bad_version).is_err(),
            "response with wrong jsonrpc version must fail"
        );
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
    fn runtime_config_validate_bounds_and_naming_style_all() {
        assert_eq!(
            NamingStyle::default_styles().as_slice(),
            &NamingStyle::ALL,
            "NamingStyle::ALL matches default_styles"
        );
        let base = RuntimeConfig::default();
        assert!(base.validate().is_ok(), "default config must validate");

        let mut dup = base.clone();
        dup.providers.push(ProviderConfig::default_google());
        assert!(
            matches!(dup.validate(), Err(ProtocolError::InvalidConfig(_))),
            "duplicate provider id rejected"
        );

        let mut empty_id = base.clone();
        empty_id.providers[0].id = "  ".to_owned();
        assert!(empty_id.validate().is_err(), "empty provider id rejected");

        let mut zero_timeout = base.clone();
        zero_timeout.providers[0].timeout_ms = Some(0);
        assert!(
            zero_timeout.validate().is_err(),
            "provider timeoutMs=0 rejected"
        );

        let mut bad_rl = base.clone();
        bad_rl.providers[0].rate_limit = Some(RateLimitConfig {
            max_concurrency: 0,
            requests_per_sec: 1.0,
            burst: 1,
        });
        assert!(bad_rl.validate().is_err(), "max_concurrency=0 rejected");
        bad_rl.providers[0].rate_limit = Some(RateLimitConfig {
            max_concurrency: 1,
            requests_per_sec: f64::NAN,
            burst: 1,
        });
        assert!(bad_rl.validate().is_err(), "NaN requests_per_sec rejected");
        bad_rl.providers[0].rate_limit = Some(RateLimitConfig {
            max_concurrency: 1,
            requests_per_sec: 0.0,
            burst: 1,
        });
        assert!(bad_rl.validate().is_err(), "0 requests_per_sec rejected");
        bad_rl.providers[0].rate_limit = Some(RateLimitConfig {
            max_concurrency: 1,
            requests_per_sec: 1.0,
            burst: 0,
        });
        assert!(bad_rl.validate().is_err(), "burst=0 rejected");

        let mut bad_batch = base.clone();
        bad_batch.providers[0].batch = Some(BatchConfig {
            max_items: 0,
            max_chars: 100,
        });
        assert!(bad_batch.validate().is_err(), "batch max_items=0 rejected");
        bad_batch.providers[0].batch = Some(BatchConfig {
            max_items: 1,
            max_chars: 0,
        });
        assert!(bad_batch.validate().is_err(), "batch max_chars=0 rejected");

        let mut bad_cb = base.clone();
        bad_cb.circuit_breaker.jitter_ratio = 0.6;
        assert!(bad_cb.validate().is_err(), "jitter_ratio > 0.5 rejected");
        bad_cb.circuit_breaker.jitter_ratio = f64::NAN;
        assert!(bad_cb.validate().is_err(), "NaN jitter_ratio rejected");
        bad_cb.circuit_breaker.jitter_ratio = 0.5;
        assert!(bad_cb.validate().is_ok(), "jitter_ratio == 0.5 accepted");
        bad_cb.circuit_breaker.max_cooldown_secs = bad_cb.circuit_breaker.base_cooldown_secs - 1;
        assert!(
            bad_cb.validate().is_err(),
            "max_cooldown_secs < base_cooldown_secs rejected"
        );
        bad_cb.circuit_breaker.max_cooldown_secs =
            bad_cb.circuit_breaker.captcha_base_cooldown_secs - 1;
        assert!(
            bad_cb.validate().is_err(),
            "max_cooldown_secs < captcha_base_cooldown_secs rejected"
        );
        bad_cb.circuit_breaker.max_cooldown_secs = base.circuit_breaker.max_cooldown_secs;
        bad_cb.circuit_breaker.jitter_ratio = 0.1;
        bad_cb.circuit_breaker.failure_threshold = 0;
        assert!(bad_cb.validate().is_err(), "failure_threshold=0 rejected");

        let mut bad_misc = base;
        bad_misc.cache.ttl_days = 0;
        assert!(bad_misc.validate().is_err(), "ttl_days=0 rejected");
        bad_misc.cache.ttl_days = 1;
        bad_misc.extract.max_file_size_bytes = 1023;
        assert!(
            bad_misc.validate().is_err(),
            "max_file_size_bytes < 1024 rejected"
        );
        bad_misc.extract.max_file_size_bytes = 1024;
        bad_misc.browse.max_line_width = 19;
        assert!(bad_misc.validate().is_err(), "max_line_width < 20 rejected");
        bad_misc.browse.max_line_width = 20;
        bad_misc.sidebar.max_history_entries = 0;
        assert!(
            bad_misc.validate().is_err(),
            "max_history_entries=0 rejected"
        );
    }

    #[test]
    fn parse_line_direct_extraction_handles_missing_params_and_bad_types() {
        let notif = IncomingMessage::parse_line(r#"{"jsonrpc":"2.0","method":"rstrans/ping"}"#)
            .expect("notification without params should parse");
        match notif {
            IncomingMessage::Notification(n) => {
                assert_eq!(n.method, "rstrans/ping", "method preserved");
                assert!(n.params.is_null(), "missing params defaults to Value::Null");
            }
            IncomingMessage::Request(_) => panic!("expected Notification"),
        }

        let str_req = IncomingMessage::parse_line(
            r#"{"jsonrpc":"2.0","id":"req-1","method":"rstrans/ping","params":{"ok":true}}"#,
        )
        .expect("string-id request should parse");
        match str_req {
            IncomingMessage::Request(r) => {
                assert_eq!(
                    r.id,
                    RequestId::String("req-1".to_owned()),
                    "string id preserved"
                );
                assert_eq!(r.params["ok"], serde_json::json!(true), "params preserved");
            }
            IncomingMessage::Notification(_) => panic!("expected Request"),
        }

        assert!(
            IncomingMessage::parse_line(r#"{"jsonrpc":2,"method":"m"}"#).is_err(),
            "non-string jsonrpc must be rejected"
        );
        assert!(
            IncomingMessage::parse_line(r#"{"jsonrpc":"2.0","method":123}"#).is_err(),
            "non-string method must be rejected"
        );
        assert!(
            IncomingMessage::parse_line(r#"{"jsonrpc":"2.0","id":[1],"method":"m"}"#).is_err(),
            "array id must be rejected"
        );
    }

    #[test]
    fn hover_display_mode_supports_prepend_above_and_rejects_original_only() {
        let prepend: HoverDisplayMode = serde_json::from_str(r#""prependAbove""#).unwrap();
        assert_eq!(prepend, HoverDisplayMode::PrependAbove);
        assert_eq!(
            serde_json::to_string(&prepend).unwrap(),
            r#""prependAbove""#
        );

        assert!(serde_json::from_str::<HoverDisplayMode>(r#""originalOnly""#).is_err());
    }
}
