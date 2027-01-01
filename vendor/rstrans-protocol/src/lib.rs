//! Shared configuration, geometry, and runtime DTO contracts for `rstrans`.

pub mod config;
pub mod error;
pub mod types;

#[cfg(test)]
mod tests {
    use crate::config::{
        HoverDisplayMode, LanguagesConfig, NetworkConfig, ProviderConfig, ProviderType,
        RuntimeConfig,
    };
    use crate::error::ProtocolError;
    use crate::types::{
        CacheStatsResponse, CircuitBreakerStateKind, DocSyncParams, Position, Range,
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
        assert_send_sync::<CircuitBreakerStateKind>();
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
        assert_eq!(cfg.languages.target, "zh-CN", "default target language");
        assert_eq!(cfg.languages.secondary, "en", "default secondary language");

        let partial: LanguagesConfig =
            serde_json::from_str(r#"{"source":"en"}"#).expect("partial languages deserializes");
        assert_eq!(partial.source, "en", "explicit source preserved");
        assert_eq!(
            partial.target, "zh-CN",
            "partial languages keeps zh-CN target default"
        );
        assert_eq!(
            partial.secondary, "en",
            "partial languages keeps en secondary default"
        );
        assert!(
            partial.skip_if_target_lang,
            "partial languages keeps skip_if_target_lang default"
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
    fn optional_config_fields_are_omitted_when_none() {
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

    #[test]
    fn all_provider_type_variants_round_trip_and_reject_non_camel_case() {
        use std::collections::HashSet;

        let cases = [
            (ProviderType::Google2, r#""google2""#),
            (ProviderType::Google, r#""google""#),
            (ProviderType::Bing, r#""bing""#),
            (ProviderType::OpenaiCompatible, r#""openaiCompatible""#),
        ];

        let mut seen = HashSet::new();
        for (variant, expected_json) in cases {
            let encoded = serde_json::to_string(&variant).expect("serialize ProviderType");
            assert_eq!(encoded, expected_json, "camelCase serialization mismatch");
            let decoded: ProviderType =
                serde_json::from_str(&encoded).expect("deserialize ProviderType");
            assert_eq!(decoded, variant, "round-trip mismatch");
            assert!(seen.insert(decoded), "variants must be distinct in HashSet");
        }
        assert_eq!(seen.len(), 4, "all 4 ProviderType variants covered");

        for invalid in [
            r#""openai_compatible""#,
            r#""Google""#,
            r#""Google2""#,
            r#""deepl""#,
            r#""""#,
        ] {
            assert!(
                serde_json::from_str::<ProviderType>(invalid).is_err(),
                "invalid ProviderType {invalid} must be rejected"
            );
        }
    }

    #[test]
    fn hover_display_mode_and_circuit_breaker_state_variants_serde() {
        use std::collections::HashSet;

        assert_eq!(
            HoverDisplayMode::default(),
            HoverDisplayMode::Replace,
            "HoverDisplayMode default must be Replace"
        );
        let mut hover_set = HashSet::new();
        for (variant, expected) in [
            (HoverDisplayMode::Replace, r#""replace""#),
            (HoverDisplayMode::AppendBelow, r#""appendBelow""#),
            (HoverDisplayMode::PrependAbove, r#""prependAbove""#),
        ] {
            let encoded = serde_json::to_string(&variant).expect("serialize HoverDisplayMode");
            assert_eq!(encoded, expected, "HoverDisplayMode camelCase mismatch");
            let decoded: HoverDisplayMode =
                serde_json::from_str(&encoded).expect("deserialize HoverDisplayMode");
            assert_eq!(decoded, variant, "HoverDisplayMode round-trip");
            assert!(hover_set.insert(decoded), "distinct HoverDisplayMode");
        }
        for bad in [r#""append_below""#, r#""prepend_above""#, r#""Replace""#] {
            assert!(
                serde_json::from_str::<HoverDisplayMode>(bad).is_err(),
                "non-camelCase HoverDisplayMode {bad} must fail"
            );
        }

        let mut cb_set = HashSet::new();
        for (variant, expected) in [
            (CircuitBreakerStateKind::Closed, r#""closed""#),
            (CircuitBreakerStateKind::Open, r#""open""#),
            (CircuitBreakerStateKind::HalfOpen, r#""halfOpen""#),
        ] {
            let encoded =
                serde_json::to_string(&variant).expect("serialize CircuitBreakerStateKind");
            assert_eq!(
                encoded, expected,
                "CircuitBreakerStateKind camelCase mismatch"
            );
            let decoded: CircuitBreakerStateKind =
                serde_json::from_str(&encoded).expect("deserialize CircuitBreakerStateKind");
            assert_eq!(decoded, variant, "CircuitBreakerStateKind round-trip");
            assert!(cb_set.insert(decoded), "distinct CircuitBreakerStateKind");
        }
        for bad in [r#""half_open""#, r#""Open""#, r#""tripped""#] {
            assert!(
                serde_json::from_str::<CircuitBreakerStateKind>(bad).is_err(),
                "invalid CircuitBreakerStateKind {bad} must fail"
            );
        }
    }

    #[test]
    fn partial_json_defaults_for_every_nested_config_struct() {
        use crate::config::{
            BatchConfig, CacheConfig, CircuitBreakerConfig, ExtractConfig, GlossaryConfig,
            RateLimitConfig,
        };

        assert_eq!(
            serde_json::from_str::<RuntimeConfig>("{}").expect("empty RuntimeConfig"),
            RuntimeConfig::default(),
            "empty JSON matches RuntimeConfig::default()"
        );

        let rl: RateLimitConfig =
            serde_json::from_str(r#"{"burst":16}"#).expect("partial RateLimitConfig");
        assert_eq!(
            rl.max_concurrency,
            RateLimitConfig::default().max_concurrency
        );
        assert_eq!(
            rl.requests_per_sec,
            RateLimitConfig::default().requests_per_sec
        );
        assert_eq!(rl.burst, 16);

        let batch: BatchConfig =
            serde_json::from_str(r#"{"maxItems":5}"#).expect("partial BatchConfig");
        assert_eq!(batch.max_items, 5);
        assert_eq!(batch.max_chars, BatchConfig::default().max_chars);

        let langs: LanguagesConfig =
            serde_json::from_str(r#"{"skipIfTargetLang":false}"#).expect("partial LanguagesConfig");
        assert_eq!(langs.source, "auto");
        assert_eq!(langs.target, "zh-CN");
        assert_eq!(langs.secondary, "en");
        assert!(!langs.skip_if_target_lang);

        let net: NetworkConfig =
            serde_json::from_str(r#"{"timeoutMs":2500}"#).expect("partial NetworkConfig");
        assert_eq!(net.proxy, None);
        assert_eq!(net.timeout_ms, 2500);

        let cb: CircuitBreakerConfig = serde_json::from_str(r#"{"captchaBaseCooldownSecs":90}"#)
            .expect("partial CircuitBreakerConfig");
        assert_eq!(cb.base_cooldown_secs, 30);
        assert_eq!(cb.captcha_base_cooldown_secs, 90);
        assert_eq!(cb.max_cooldown_secs, 300);
        assert_eq!(cb.failure_threshold, 3);
        assert_eq!(cb.jitter_ratio, 0.1);

        let cache: CacheConfig =
            serde_json::from_str(r#"{"maxDiskEntries":42}"#).expect("partial CacheConfig");
        assert!(cache.enabled);
        assert_eq!(cache.max_memory_entries, 5_000);
        assert_eq!(cache.max_disk_entries, 42);
        assert_eq!(cache.ttl_days, 30);

        let extract: ExtractConfig = serde_json::from_str(r#"{"filterTrivialStrings":false}"#)
            .expect("partial ExtractConfig");
        assert_eq!(extract.max_file_size_bytes, 2_097_152);
        assert!(extract.merge_adjacent_line_comments);
        assert!(!extract.filter_trivial_strings);

        let glossary: GlossaryConfig = serde_json::from_str(r#"{"useBuiltinTechTerms":false}"#)
            .expect("partial GlossaryConfig");
        assert!(glossary.enabled);
        assert!(!glossary.use_builtin_tech_terms);
        assert_eq!(glossary.do_not_translate, Vec::<String>::new());
        assert_eq!(glossary.terms.len(), 0);
    }

    #[test]
    fn camel_case_vs_snake_case_and_unknown_fields_handling() {
        let snake_payload = json!({
            "providers": [{
                "id": "p1",
                "type": "openaiCompatible",
                "base_url": "https://ignored.example/v1",
                "api_key_env": "IGNORED_ENV",
                "timeout_ms": 999,
                "unknownProviderField": 123
            }],
            "languages": {
                "skip_if_target_lang": false,
                "extraLang": "ignored"
            },
            "network": {
                "timeout_ms": 1234,
                "unknownNet": true
            },
            "circuit_breaker": {
                "failure_threshold": 99
            },
            "circuitBreaker": {
                "base_cooldown_secs": 999,
                "extraCb": 1
            },
            "cache": {
                "max_memory_entries": 1,
                "max_disk_entries": 1,
                "ttl_days": 1,
                "extraCache": "x"
            },
            "extract": {
                "max_file_size_bytes": 4096,
                "merge_adjacent_line_comments": false,
                "extraExtract": []
            },
            "glossary": {
                "use_builtin_tech_terms": false,
                "do_not_translate": ["ignored"],
                "extraGlossary": {}
            },
            "topLevelUnknown": "ignored"
        });

        let cfg: RuntimeConfig =
            serde_json::from_value(snake_payload).expect("unknown/snake_case fields ignored");
        assert_eq!(
            cfg.providers[0].base_url, None,
            "base_url snake_case ignored"
        );
        assert_eq!(
            cfg.providers[0].api_key_env, None,
            "api_key_env snake_case ignored"
        );
        assert_eq!(
            cfg.providers[0].timeout_ms, None,
            "provider timeout_ms snake_case ignored"
        );
        assert!(
            cfg.languages.skip_if_target_lang,
            "skip_if_target_lang snake_case ignored"
        );
        assert_eq!(
            cfg.network.timeout_ms, 15_000,
            "network timeout_ms snake_case ignored"
        );
        assert_eq!(
            cfg.circuit_breaker.base_cooldown_secs, 30,
            "base_cooldown_secs snake_case ignored"
        );
        assert_eq!(
            cfg.cache.max_memory_entries, 5_000,
            "cache snake_case ignored"
        );
        assert_eq!(
            cfg.extract.max_file_size_bytes, 2_097_152,
            "extract snake_case ignored"
        );
        assert!(
            cfg.glossary.use_builtin_tech_terms,
            "glossary snake_case ignored"
        );
        assert_eq!(
            cfg.glossary.do_not_translate,
            Vec::<String>::new(),
            "do_not_translate snake_case ignored"
        );

        // Required camelCase DTO fields reject snake_case substitutes.
        assert!(
            serde_json::from_str::<DocSyncParams>(
                r#"{"uri":"file:///a.rs","version":1,"language_id":"rust","text":""}"#,
            )
            .is_err(),
            "DocSyncParams must reject snake_case language_id"
        );
        assert!(
            serde_json::from_str::<CacheStatsResponse>(
                r#"{"memory_entries":0,"disk_entries":0,"hits":0,"misses":0,"db_size_bytes":0}"#,
            )
            .is_err(),
            "CacheStatsResponse must reject snake_case keys"
        );
    }

    #[test]
    fn provider_config_full_fields_and_glossary_btreemap_round_trip() {
        use crate::config::{BatchConfig, GlossaryConfig, RateLimitConfig};
        use std::collections::BTreeMap;

        assert_eq!(
            ProviderConfig::default(),
            ProviderConfig::default_google(),
            "ProviderConfig::default() must equal default_google()"
        );

        let full = ProviderConfig {
            id: "custom-llm".to_owned(),
            r#type: ProviderType::OpenaiCompatible,
            enabled: false,
            mirror: Some("mirror.example".to_owned()),
            base_url: Some("https://api.example/v1".to_owned()),
            model: Some("mini-1".to_owned()),
            api_key_env: Some("CUSTOM_KEY_ENV".to_owned()),
            api_key: Some("test-placeholder-token".to_owned()),
            rate_limit: Some(RateLimitConfig {
                max_concurrency: 4,
                requests_per_sec: 12.5,
                burst: 20,
            }),
            batch: Some(BatchConfig {
                max_items: 50,
                max_chars: 8_000,
            }),
            timeout_ms: Some(25_000),
        };
        let encoded = serde_json::to_value(&full).expect("serialize full ProviderConfig");
        let obj = encoded.as_object().expect("provider JSON object");
        for key in [
            "id",
            "type",
            "enabled",
            "mirror",
            "baseUrl",
            "model",
            "apiKeyEnv",
            "apiKey",
            "rateLimit",
            "batch",
            "timeoutMs",
        ] {
            assert!(
                obj.contains_key(key),
                "populated key {key} must be serialized"
            );
        }
        let decoded: ProviderConfig =
            serde_json::from_value(encoded).expect("deserialize full ProviderConfig");
        assert_eq!(decoded, full, "full ProviderConfig round-trips identically");

        let mut terms = BTreeMap::new();
        terms.insert("zeta".to_owned(), "泽塔".to_owned());
        terms.insert("alpha".to_owned(), "阿尔法".to_owned());
        let glossary = GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: false,
            do_not_translate: vec!["tokio".to_owned(), "serde".to_owned()],
            terms,
        };
        let g_json = serde_json::to_string(&glossary).expect("serialize GlossaryConfig");
        let alpha_pos = g_json.find("\"alpha\"").expect("alpha in JSON");
        let zeta_pos = g_json.find("\"zeta\"").expect("zeta in JSON");
        assert!(alpha_pos < zeta_pos, "BTreeMap terms serialize sorted");
        let g_decoded: GlossaryConfig =
            serde_json::from_str(&g_json).expect("deserialize GlossaryConfig");
        assert_eq!(g_decoded, glossary, "GlossaryConfig round-trips");
    }

    #[test]
    fn network_config_debug_redaction_edge_cases() {
        let none_cfg = NetworkConfig::default();
        let none_fmt = format!("{none_cfg:?}");
        assert!(none_fmt.contains("None"), "None proxy formatted as None");
        assert!(
            !none_fmt.contains("[REDACTED]"),
            "None proxy must not display [REDACTED]"
        );

        let with_path = NetworkConfig {
            proxy: Some("https://u:pw@proxy.local:8443/sub?k=v#frag".to_owned()),
            timeout_ms: 1_000,
        };
        let path_fmt = format!("{with_path:?}");
        assert!(
            path_fmt.contains("https://[REDACTED]@proxy.local:8443/sub?k=v#frag"),
            "path/query/fragment preserved after redaction: {path_fmt}"
        );
        assert!(!path_fmt.contains("pw"), "password redacted: {path_fmt}");

        let at_in_pass = NetworkConfig {
            proxy: Some("http://user:p@ss@127.0.0.1:8080".to_owned()),
            timeout_ms: 1_000,
        };
        let at_fmt = format!("{at_in_pass:?}");
        assert!(
            at_fmt.contains("http://[REDACTED]@127.0.0.1:8080"),
            "rsplit_once('@') handles @ in password: {at_fmt}"
        );
        assert!(!at_fmt.contains("p@ss"), "password with @ redacted");

        let user_only = NetworkConfig {
            proxy: Some("socks5://alice@127.0.0.1:1080".to_owned()),
            timeout_ms: 1_000,
        };
        let user_fmt = format!("{user_only:?}");
        assert!(
            user_fmt.contains("socks5://[REDACTED]@127.0.0.1:1080"),
            "user-only proxy redacted: {user_fmt}"
        );

        let schemeless_plain = NetworkConfig {
            proxy: Some("127.0.0.1:8080".to_owned()),
            timeout_ms: 1_000,
        };
        assert!(
            format!("{schemeless_plain:?}").contains("127.0.0.1:8080"),
            "schemeless host without @ preserved"
        );
    }

    #[test]
    fn network_config_debug_redacts_combined_at_delimiters_and_invalid_schemes() {
        for (raw, secret_fragment, expected_host) in [
            (
                "http://alice:p@ss/123@127.0.0.1:8080",
                "ss/123",
                "http://[REDACTED]@127.0.0.1:8080",
            ),
            (
                "http://alice:p@ss?foo@127.0.0.1:8080",
                "ss?foo",
                "http://[REDACTED]@127.0.0.1:8080",
            ),
            (
                "http://alice:p@ss#bar@127.0.0.1:8080",
                "ss#bar",
                "http://[REDACTED]@127.0.0.1:8080",
            ),
            (
                "socks5+tls://alice:p@ss/x@proxy.local:1080",
                "ss/x",
                "socks5+tls://[REDACTED]@proxy.local:1080",
            ),
        ] {
            let cfg = NetworkConfig {
                proxy: Some(raw.to_owned()),
                timeout_ms: 1_000,
            };
            let formatted = format!("{cfg:?}");
            assert!(
                !formatted.contains("alice")
                    && !formatted.contains("p@ss")
                    && !formatted.contains(secret_fragment),
                "Debug must not leak password with @ and delimiter: {formatted}"
            );
            assert!(
                formatted.contains(expected_host),
                "Debug must keep valid scheme and host: {formatted}"
            );
        }

        let schemeless_with_sep = NetworkConfig {
            proxy: Some("alice:p://w@127.0.0.1:8080".to_owned()),
            timeout_ms: 1_000,
        };
        let sep_fmt = format!("{schemeless_with_sep:?}");
        assert!(
            !sep_fmt.contains("alice") && !sep_fmt.contains("p://w"),
            "Debug must redact schemeless credentials containing ://: {sep_fmt}"
        );
        assert!(
            sep_fmt.contains("\"[REDACTED]\""),
            "invalid scheme with @ must collapse to [REDACTED]: {sep_fmt}"
        );
    }

    #[test]
    fn position_and_range_ordering_and_serde_edge_cases() {
        use std::collections::HashSet;

        let zero = Position::default();
        assert_eq!(
            zero,
            Position {
                line: 0,
                character: 0
            }
        );
        let ordered = [
            Position {
                line: 0,
                character: 0,
            },
            Position {
                line: 0,
                character: u32::MAX,
            },
            Position {
                line: 1,
                character: 0,
            },
            Position {
                line: 1,
                character: 1,
            },
            Position {
                line: u32::MAX,
                character: 0,
            },
            Position {
                line: u32::MAX,
                character: u32::MAX,
            },
        ];
        for pair in ordered.windows(2) {
            assert!(pair[0] < pair[1], "{:?} must be < {:?}", pair[0], pair[1]);
        }
        let pos_set: HashSet<Position> = ordered.into_iter().collect();
        assert_eq!(pos_set.len(), 6, "all distinct Positions hash distinctly");

        let empty_range = Range::default();
        assert_eq!(empty_range.start, zero);
        assert_eq!(empty_range.end, zero);
        let forward = Range {
            start: Position {
                line: 1,
                character: 2,
            },
            end: Position {
                line: 3,
                character: 4,
            },
        };
        let inverted = Range {
            start: forward.end,
            end: forward.start,
        };
        assert_ne!(forward, inverted, "swapped Range endpoints are not equal");
        let range_json = serde_json::to_string(&forward).expect("serialize Range");
        assert_eq!(
            serde_json::from_str::<Range>(&range_json).expect("deserialize Range"),
            forward
        );
        assert!(
            serde_json::from_str::<Range>(r#"{"start":{"line":0,"character":0}}"#).is_err(),
            "Range requires end"
        );
    }

    #[test]
    fn doc_sync_cache_stats_and_error_edge_cases() {
        use std::error::Error as _;

        let sync = DocSyncParams {
            uri: "file:///tmp/demo.rs".to_owned(),
            version: i32::MIN,
            language_id: "rust".to_owned(),
            text: "// 注释\nlet x = \"🚀\";\r\n".to_owned(),
        };
        let sync_json = serde_json::to_string(&sync).expect("serialize DocSyncParams");
        assert!(sync_json.contains("\"languageId\""), "camelCase languageId");
        assert_eq!(
            serde_json::from_str::<DocSyncParams>(&sync_json).expect("deserialize DocSyncParams"),
            sync
        );

        let stats = CacheStatsResponse {
            memory_entries: usize::MAX,
            disk_entries: 0,
            hits: u64::MAX,
            misses: 42,
            db_size_bytes: 1_048_576,
        };
        let stats_json = serde_json::to_string(&stats).expect("serialize CacheStatsResponse");
        assert!(
            stats_json.contains("\"dbSizeBytes\""),
            "camelCase dbSizeBytes"
        );
        assert_eq!(
            serde_json::from_str::<CacheStatsResponse>(&stats_json)
                .expect("deserialize CacheStatsResponse"),
            stats
        );

        let err = ProtocolError::InvalidConfig("field invalid".to_owned());
        assert_eq!(err.to_string(), "invalid config: field invalid");
        assert!(err.source().is_none(), "ProtocolError has no source error");
    }

    #[test]
    fn runtime_config_full_populated_round_trip_and_validation() {
        use crate::config::{
            BatchConfig, CacheConfig, CircuitBreakerConfig, ExtractConfig, GlossaryConfig,
            RateLimitConfig,
        };
        use std::collections::BTreeMap;

        let mut terms = BTreeMap::new();
        terms.insert("trait".to_owned(), "特征".to_owned());
        terms.insert("borrow".to_owned(), "借用".to_owned());

        let g2 = ProviderConfig {
            id: "g2".to_owned(),
            r#type: ProviderType::Google2,
            mirror: Some("translate.example".to_owned()),
            api_key: Some(String::new()),
            rate_limit: Some(RateLimitConfig {
                max_concurrency: 3,
                requests_per_sec: 5.5,
                burst: 10,
            }),
            batch: Some(BatchConfig {
                max_items: 15,
                max_chars: 3_000,
            }),
            timeout_ms: Some(8_000),
            ..ProviderConfig::default_google()
        };
        let bing = ProviderConfig {
            id: "bing-primary".to_owned(),
            r#type: ProviderType::Bing,
            enabled: false,
            ..ProviderConfig::default_google()
        };
        let llm = ProviderConfig {
            id: "llm-fallback".to_owned(),
            r#type: ProviderType::OpenaiCompatible,
            base_url: Some("https://llm.example/v1".to_owned()),
            model: Some("test-mini".to_owned()),
            api_key_env: Some("TEST_LLM_KEY".to_owned()),
            timeout_ms: Some(20_000),
            ..ProviderConfig::default_google()
        };

        let full = RuntimeConfig {
            providers: vec![ProviderConfig::default_google(), g2, bing, llm],
            languages: LanguagesConfig {
                source: "en-US".to_owned(),
                target: "zh-Hans-CN".to_owned(),
                secondary: "ja".to_owned(),
                skip_if_target_lang: false,
            },
            network: NetworkConfig {
                proxy: Some("http://@127.0.0.1:8080".to_owned()),
                timeout_ms: 12_000,
            },
            circuit_breaker: CircuitBreakerConfig {
                base_cooldown_secs: 15,
                captcha_base_cooldown_secs: 45,
                max_cooldown_secs: 180,
                failure_threshold: 5,
                jitter_ratio: 0.25,
            },
            cache: CacheConfig {
                enabled: true,
                max_memory_entries: 1_000,
                max_disk_entries: 25_000,
                ttl_days: 7,
            },
            extract: ExtractConfig {
                max_file_size_bytes: 524_288,
                merge_adjacent_line_comments: false,
                filter_trivial_strings: false,
            },
            glossary: GlossaryConfig {
                enabled: true,
                use_builtin_tech_terms: false,
                do_not_translate: vec!["async".to_owned()],
                terms,
            },
        };

        assert!(full.validate().is_ok(), "full RuntimeConfig must validate");
        assert!(
            format!("{:?}", full.providers[1]).contains("[REDACTED]"),
            "empty Some(\"\") api_key still shows [REDACTED]"
        );
        assert!(
            format!("{:?}", full.network).contains("http://[REDACTED]@127.0.0.1:8080"),
            "empty userinfo before @ still redacts cleanly"
        );

        let serialized = serde_json::to_string(&full).expect("serialize full RuntimeConfig");
        let deserialized: RuntimeConfig =
            serde_json::from_str(&serialized).expect("deserialize full RuntimeConfig");
        assert_eq!(deserialized, full, "full RuntimeConfig round-trips");
    }
}
