//! Offline integration and `wiremock` tests covering all 6 anti-429 layers,
//! 4 providers, glossary/placeholder protection, language detection, and naming.

use rstrans_engine::TranslationProvider;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rstrans_engine::{
    BatchTranslateItem, BatchTranslateRequest, BoxFuture, CircuitBreaker, Clock, EngineError,
    Glossary, NoopStore, ProtectionStyle, ProviderEnabled, SkipTargetLang, StoreEntry, StoreKey,
    TranslationEngine, TranslationStore, TripReason, detect_language, is_target_language,
    parse_retry_after, protect, restore,
};
use rstrans_protocol::config::{
    CircuitBreakerConfig, GlossaryConfig, ProviderConfig, ProviderType, RateLimitConfig,
    RuntimeConfig,
};
use rstrans_protocol::types::CircuitBreakerStateKind;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Deterministic injectable clock for testing cooldowns and `Retry-After` without sleeping.
#[derive(Debug, Clone)]
struct MockClock {
    now: Arc<Mutex<Instant>>,
}

impl MockClock {
    fn new() -> Self {
        Self {
            now: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn advance(&self, duration: Duration) {
        let mut guard = self.now.lock().expect("mock clock mutex");
        *guard += duration;
    }
}

impl Clock for MockClock {
    fn now(&self) -> Instant {
        *self.now.lock().expect("mock clock mutex")
    }
}

/// In-memory `TranslationStore` used for cache-before-circuit and persistence assertions.
#[derive(Debug, Default)]
struct InMemoryTestStore {
    map: Mutex<HashMap<String, String>>,
}

impl InMemoryTestStore {
    fn insert(&self, key: &StoreKey, translation: &str) {
        self.map
            .lock()
            .expect("store mutex")
            .insert(key.blake3_hex(), translation.to_owned());
    }

    fn len(&self) -> usize {
        self.map.lock().expect("store mutex").len()
    }
}

impl TranslationStore for InMemoryTestStore {
    fn get_batch<'a>(
        &'a self,
        keys: &'a [rstrans_engine::StoreKeyRef<'a>],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
        let hits: Vec<Option<String>> = {
            let map = self.map.lock().expect("store mutex");
            keys.iter()
                .map(|k| map.get(&k.blake3_hex()).cloned())
                .collect()
        };
        Box::pin(async move { Ok(hits) })
    }

    fn put_batch(&self, entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
        {
            let mut map = self.map.lock().expect("store mutex");
            for entry in entries {
                map.insert(entry.key.blake3_hex(), entry.translation);
            }
        }
        Box::pin(async { Ok(()) })
    }
}

fn fast_rl() -> RateLimitConfig {
    RateLimitConfig {
        max_concurrency: 4,
        requests_per_sec: 100.0,
        burst: 20,
    }
}

fn deterministic_cb() -> CircuitBreakerConfig {
    CircuitBreakerConfig {
        base_cooldown_secs: 30,
        captcha_base_cooldown_secs: 60,
        max_cooldown_secs: 300,
        failure_threshold: 3,
        jitter_ratio: 0.0,
    }
}

fn google2_cfg(id: &str, base_url: &str) -> ProviderConfig {
    ProviderConfig {
        id: id.to_owned(),
        r#type: ProviderType::Google2,
        enabled: true,
        mirror: None,
        base_url: Some(base_url.to_owned()),
        model: None,
        api_key_env: None,
        api_key: Some("test-google2-key".to_owned()),
        rate_limit: Some(fast_rl()),
        batch: None,
        timeout_ms: Some(5_000),
    }
}

fn bing_cfg(id: &str, base_url: &str) -> ProviderConfig {
    ProviderConfig {
        id: id.to_owned(),
        r#type: ProviderType::Bing,
        enabled: true,
        mirror: None,
        base_url: Some(base_url.to_owned()),
        model: None,
        api_key_env: None,
        api_key: None,
        rate_limit: Some(fast_rl()),
        batch: None,
        timeout_ms: Some(5_000),
    }
}

fn openai_cfg(id: &str, base_url: &str, api_key: Option<&str>) -> ProviderConfig {
    ProviderConfig {
        id: id.to_owned(),
        r#type: ProviderType::OpenaiCompatible,
        enabled: true,
        mirror: None,
        base_url: Some(base_url.to_owned()),
        model: Some("test-model".to_owned()),
        api_key_env: None,
        api_key: api_key.map(str::to_owned),
        rate_limit: Some(fast_rl()),
        batch: None,
        timeout_ms: Some(5_000),
    }
}

fn base_config(providers: Vec<ProviderConfig>) -> RuntimeConfig {
    RuntimeConfig {
        providers,
        circuit_breaker: deterministic_cb(),
        glossary: GlossaryConfig {
            enabled: false,
            ..GlossaryConfig::default()
        },
        ..RuntimeConfig::default()
    }
}

async fn translate_single(
    engine: &TranslationEngine,
    text: &str,
    source_lang: Option<&str>,
    target_lang: Option<&str>,
    skip_target_lang: SkipTargetLang,
    cancel: CancellationToken,
) -> Result<BatchTranslateItem, EngineError> {
    let mut res = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec![text.to_owned()],
                source_lang: source_lang.map(str::to_owned),
                target_lang: target_lang.map(str::to_owned),
                skip_target_lang,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            cancel,
        )
        .await?;
    res.items
        .pop()
        .ok_or_else(|| EngineError::InvalidResponse("empty batch result".to_owned()))
}

// 1. HTTP 429 trips Open immediately with 0 local retries (exact 1 request).
#[tokio::test]
async fn test_429_trips_open_immediately_with_zero_retries() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429).set_body_string("Too Many Requests"))
        .expect(1)
        .mount(&server)
        .await;

    let clock = Arc::new(MockClock::new());
    let engine = TranslationEngine::with_clock(
        base_config(vec![google2_cfg("google2", &server.uri())]),
        Arc::new(NoopStore),
        clock,
    )
    .unwrap();

    let err = translate_single(
        &engine,
        "hello world",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, EngineError::AllProvidersRateLimited { .. }),
        "expected AllProvidersRateLimited, got {err:?}"
    );
    let states = engine.provider_circuit_states();
    assert_eq!(states.len(), 1, "expected 1 provider status");
    assert_eq!(
        states[0].0,
        CircuitBreakerStateKind::Open,
        "expected breaker to trip Open on first 429"
    );

    // Second call must fail fast without hitting the mock server again.
    let err2 = translate_single(
        &engine,
        "another sentence",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err2, EngineError::AllProvidersRateLimited { .. }),
        "expected fail-fast AllProvidersRateLimited, got {err2:?}"
    );
}

// 2. HTTP 200 Google CAPTCHA / "unusual traffic" HTML trips Open with captcha_base_cooldown_secs.
#[tokio::test]
async fn test_http_200_captcha_html_trips_open_with_captcha_cooldown() {
    let server = MockServer::start().await;
    let captcha_html = r"<html><head><title>Sorry...</title></head><body>Our systems have detected unusual traffic from your computer network. <form action='/sorry/index'></form></body></html>";
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(captcha_html))
        .expect(1)
        .mount(&server)
        .await;

    let clock = Arc::new(MockClock::new());
    let mut cfg = base_config(vec![google2_cfg("google2", &server.uri())]);
    cfg.circuit_breaker.base_cooldown_secs = 30;
    cfg.circuit_breaker.captcha_base_cooldown_secs = 60;
    cfg.circuit_breaker.jitter_ratio = 0.0;

    let engine =
        TranslationEngine::with_clock(cfg, Arc::new(NoopStore), Arc::<MockClock>::clone(&clock))
            .unwrap();

    let err = translate_single(
        &engine,
        "hello world",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            err,
            EngineError::AllProvidersRateLimited {
                next_retry_after_secs: 60
            }
        ),
        "expected 60s captcha cooldown, got {err:?}"
    );

    clock.advance(Duration::from_secs(59));
    let states = engine.provider_circuit_states();
    assert_eq!(
        states[0].0,
        CircuitBreakerStateKind::Open,
        "should still be Open after 59s"
    );
    assert_eq!(states[0].1, Some(1), "should report 1s remaining at 59s");
}

// 3. Retry-After header overrides shorter computed backoff and clamps to max_cooldown_secs.
#[tokio::test]
async fn test_retry_after_overrides_backoff_and_clamps() {
    assert_eq!(
        parse_retry_after("120"),
        Some(Duration::from_secs(120)),
        "should parse integer seconds"
    );
    assert_eq!(parse_retry_after("-5"), None, "should ignore negative");
    assert_eq!(parse_retry_after("0"), None, "should ignore zero");
    assert_eq!(parse_retry_after("invalid"), None, "should ignore invalid");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
        .expect(1)
        .mount(&server)
        .await;

    let clock = Arc::new(MockClock::new());
    let mut cfg = base_config(vec![google2_cfg("google2", &server.uri())]);
    cfg.circuit_breaker.base_cooldown_secs = 30;
    cfg.circuit_breaker.max_cooldown_secs = 300;
    cfg.circuit_breaker.jitter_ratio = 0.0;

    let engine =
        TranslationEngine::with_clock(cfg, Arc::new(NoopStore), Arc::<MockClock>::clone(&clock))
            .unwrap();
    let _ = translate_single(
        &engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        engine.provider_circuit_states()[0].1,
        Some(120),
        "Retry-After 120s should override 30s base backoff"
    );

    // Verify clamping against max_cooldown_secs.
    let cb = CircuitBreaker::with_clock(deterministic_cb(), clock);
    cb.record_failure(TripReason::RateLimited429, Some(Duration::from_secs(999)));
    assert_eq!(
        cb.retry_after_secs(),
        Some(300),
        "Retry-After 999s must clamp to max_cooldown_secs 300s"
    );
}

// 4. HalfOpen allows strictly 1 probe under concurrent load.
#[tokio::test]
async fn test_half_open_single_probe_gate() {
    let clock = Arc::new(MockClock::new());
    let cb = Arc::new(CircuitBreaker::with_clock(
        deterministic_cb(),
        Arc::<MockClock>::clone(&clock),
    ));
    cb.record_failure(TripReason::RateLimited429, None);
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Open,
        "must be Open after 429"
    );

    clock.advance(Duration::from_secs(31));

    let acquired = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(16));

    let mut handles = Vec::new();
    for _ in 0..16 {
        let cb = Arc::clone(&cb);
        let acq = Arc::clone(&acquired);
        let rej = Arc::clone(&rejected);
        let bar = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            bar.wait().await;
            match cb.acquire() {
                Ok(permit) => {
                    acq.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    permit.record_success(&cb);
                }
                Err(_) => {
                    rej.fetch_add(1, Ordering::SeqCst);
                }
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(
        acquired.load(Ordering::SeqCst),
        1,
        "exactly one concurrent caller may acquire the HalfOpen probe"
    );
    assert_eq!(
        rejected.load(Ordering::SeqCst),
        15,
        "all other 15 concurrent callers must fail fast"
    );
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Closed,
        "breaker must close after probe succeeds"
    );
}

// 5. Dropping/cancelling ProbeGuard releases HalfOpen probe slot (no deadlock).
#[test]
fn test_probe_guard_drop_releases_slot_no_deadlock() {
    let clock = Arc::new(MockClock::new());
    let cb = CircuitBreaker::with_clock(deterministic_cb(), Arc::<MockClock>::clone(&clock));
    cb.record_failure(TripReason::RateLimited429, None);
    clock.advance(Duration::from_secs(31));

    let first_permit = cb.acquire().expect("first probe should acquire");
    assert!(
        cb.acquire().is_err(),
        "second caller must be rejected while probe is in flight"
    );

    // Simulate cancellation/panic drop without calling record_success/record_failure.
    drop(first_permit);

    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::HalfOpen,
        "dropping unresolved ProbeGuard keeps breaker HalfOpen"
    );
    let second_permit = cb
        .acquire()
        .expect("probe slot must be released after ProbeGuard drop");
    second_permit.record_success(&cb);
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Closed,
        "second probe succeeding should close the breaker"
    );
}

// 6. Cache hit succeeds even when ALL providers are Open.
#[tokio::test]
async fn test_cache_hit_succeeds_when_all_providers_open() {
    let server = MockServer::start().await;
    // Expect 1 initial 429; after breaker trips, cached call must hit 0 times.
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&server)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: false,
        ..GlossaryConfig::default()
    });
    let key = StoreKey {
        provider_id: "google2".to_owned(),
        provider_fingerprint: rstrans_engine::providers::provider_config_fingerprint(
            &google2_cfg("google2", &server.uri()),
            &RuntimeConfig::default().network,
        ),
        text: "cached sentence".to_owned(),
        source_lang: "en".to_owned(),
        target_lang: "zh-CN".to_owned(),
        glossary_hash: glossary.hash().to_owned(),
        mode: rstrans_engine::TranslateMode::Standard,
    };
    store.insert(&key, "已缓存的句子");

    let clock = Arc::new(MockClock::new());
    let engine = TranslationEngine::with_clock(
        base_config(vec![google2_cfg("google2", &server.uri())]),
        store,
        clock,
    )
    .unwrap();

    // Trip the only provider Open.
    let err = translate_single(
        &engine,
        "uncached text",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, EngineError::AllProvidersRateLimited { .. }),
        "uncached request must trip breaker, got {err:?}"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open,
        "provider must be Open"
    );

    // Now request the cached item — must succeed from cache!
    let item = translate_single(
        &engine,
        "cached sentence",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect("cache hit must succeed even when all providers are Open");
    assert!(item.from_cache, "item should be marked from_cache");
    assert_eq!(item.text, "已缓存的句子", "cached text mismatch");
}

// 7. Dynamic ordered providers: single open fails, [google2, bing] fails over, [bing, google2] calls bing first.
#[tokio::test]
async fn test_dynamic_ordered_providers_failover_and_reorder() {
    let google_srv = MockServer::start().await;
    let bing_srv = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&google_srv)
        .await;

    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_string("mock-jwt"))
        .mount(&bing_srv)
        .await;

    Mock::given(method("POST"))
        .and(path("/translate"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "translations": [{ "text": "来自Bing" }] }])),
        )
        .mount(&bing_srv)
        .await;

    let clock = Arc::new(MockClock::new());

    // [google2] alone fails with AllProvidersRateLimited.
    let engine = TranslationEngine::with_clock(
        base_config(vec![google2_cfg("google2", &google_srv.uri())]),
        Arc::new(NoopStore),
        clock,
    )
    .unwrap();

    let err = translate_single(
        &engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, EngineError::AllProvidersRateLimited { .. }),
        "single rate-limited provider must return AllProvidersRateLimited"
    );

    // [google2, bing] fails over to bing.
    engine
        .update_config(base_config(vec![
            google2_cfg("google2", &google_srv.uri()),
            bing_cfg("bing", &bing_srv.uri()),
        ]))
        .unwrap();

    let res = translate_single(
        &engine,
        "hello failover",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect("should fail over to bing");
    assert_eq!(res.provider_id, "bing", "expected failover to bing");
    assert_eq!(res.text, "来自Bing", "expected bing translation");

    // Reorder to [bing, google2] with a fresh google mock expecting 0 requests.
    let untouched_google = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["来自Google"]])))
        .expect(0)
        .mount(&untouched_google)
        .await;

    engine
        .update_config(base_config(vec![
            bing_cfg("bing", &bing_srv.uri()),
            google2_cfg("google2", &untouched_google.uri()),
        ]))
        .unwrap();

    let res2 = translate_single(
        &engine,
        "hello reorder",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect("reordered [bing, google2] should call bing first");
    assert_eq!(res2.provider_id, "bing", "bing must be called first");
}

// 8. Bing 401 refreshes JWT once without tripping breaker; 401 after refresh trips breaker.
#[tokio::test]
async fn test_bing_401_refreshes_jwt_once_then_trips_on_second_401() {
    let bing_srv = MockServer::start().await;
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits_clone = Arc::clone(&auth_hits);

    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(move |_: &wiremock::Request| {
            let n = auth_hits_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_string(format!("jwt-{n}"))
        })
        .mount(&bing_srv)
        .await;

    // First token jwt-0 returns 401; refreshed token jwt-1 succeeds!
    Mock::given(method("POST"))
        .and(path("/translate"))
        .and(header("authorization", "Bearer jwt-0"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&bing_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .and(header("authorization", "Bearer jwt-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "translations": [{ "text": "刷新成功" }] }])),
        )
        .mount(&bing_srv)
        .await;

    let clock = Arc::new(MockClock::new());
    let engine = TranslationEngine::with_clock(
        base_config(vec![bing_cfg("bing", &bing_srv.uri())]),
        Arc::new(NoopStore),
        Arc::<MockClock>::clone(&clock),
    )
    .unwrap();

    let ok = translate_single(
        &engine,
        "token test",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect("bing should refresh JWT once and succeed");
    assert_eq!(ok.text, "刷新成功", "expected refreshed translation");
    assert_eq!(
        auth_hits.load(Ordering::SeqCst),
        2,
        "auth endpoint should be called exactly twice (initial + 1 refresh)"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Closed,
        "breaker must remain Closed after successful 401 JWT refresh"
    );

    // Persistent 401 after refresh MUST trip breaker Open.
    assert_persistent_bing_401_trips_breaker(clock).await;
}

async fn assert_persistent_bing_401_trips_breaker(clock: Arc<MockClock>) {
    let bad_srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_string("always-bad-jwt"))
        .mount(&bad_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .respond_with(ResponseTemplate::new(401))
        .expect(2)
        .mount(&bad_srv)
        .await;

    let engine2 = TranslationEngine::with_clock(
        base_config(vec![bing_cfg("bing", &bad_srv.uri())]),
        Arc::new(NoopStore),
        clock,
    )
    .expect("build engine2");
    let err = translate_single(
        &engine2,
        "still unauthorized",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("persistent 401 should fail");
    assert!(
        matches!(err, EngineError::Unauthorized401),
        "persistent 401 after refresh must surface Unauthorized401, got {err:?}"
    );
    assert_eq!(
        engine2.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open,
        "breaker must trip Open on 401 after refresh"
    );
    let follow_up = translate_single(
        &engine2,
        "follow up after open",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("follow-up request while Open should fail fast");
    assert!(
        matches!(follow_up, EngineError::AllProvidersRateLimited { .. }),
        "follow-up request while Open should fail fast as AllProvidersRateLimited, got {follow_up:?}"
    );
}

// 9. Code placeholders, URLs, format specifiers, and glossary DNT survive intact.
#[test]
fn test_protect_and_restore_both_styles() {
    let mut terms = BTreeMap::new();
    terms.insert("rate limiter".to_owned(), "限流器".to_owned());
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: true,
        do_not_translate: vec!["MyCustomSDK".to_owned()],
        terms,
    });

    let source = "Use `tokio::spawn` with %s and {count} via ${HOME} or https://example.com/api for the rate limiter in MyCustomSDK and borrow checker:\n```rust\nlet x = 1;\n```";

    // OpaqueToken style (google / openaiCompatible).
    let masked_opaque = protect(source, ProtectionStyle::OpaqueToken, &glossary);
    assert!(
        masked_opaque.masked.contains("__RST0__"),
        "expected opaque token placeholder"
    );
    assert!(
        !masked_opaque.masked.contains("https://example.com/api"),
        "URL should be masked"
    );
    let restored_opaque = restore(&masked_opaque, &masked_opaque.masked);
    assert!(
        restored_opaque.missing_tokens.is_empty(),
        "no opaque tokens should be missing: {:?}",
        restored_opaque.missing_tokens
    );
    assert!(
        restored_opaque.text.contains("`tokio::spawn`"),
        "inline code missing"
    );
    assert!(
        restored_opaque.text.contains("https://example.com/api"),
        "URL missing"
    );
    assert!(restored_opaque.text.contains("%s"), "printf token missing");
    assert!(
        restored_opaque.text.contains("{count}"),
        "brace placeholder missing"
    );
    assert!(
        restored_opaque.text.contains("${HOME}"),
        "dollar-brace placeholder missing"
    );
    assert!(
        restored_opaque.text.contains("MyCustomSDK"),
        "custom DNT missing"
    );
    assert!(
        restored_opaque.text.contains("borrow checker"),
        "builtin DNT missing"
    );
    assert!(
        restored_opaque.text.contains("限流器"),
        "glossary term replacement missing"
    );
    assert!(
        restored_opaque.text.contains("```rust\nlet x = 1;\n```"),
        "fenced code block missing"
    );

    // HtmlSpan style (google2 / bing).
    let masked_html = protect(source, ProtectionStyle::HtmlSpan, &glossary);
    assert!(
        masked_html
            .masked
            .contains(r#"<span class="notranslate" translate="no">"#),
        "expected HTML notranslate span"
    );
    let restored_html = restore(&masked_html, &masked_html.masked);
    assert!(
        restored_html.missing_tokens.is_empty(),
        "no HTML protected spans should be missing: {:?}",
        restored_html.missing_tokens
    );
    assert!(
        restored_html.text.contains("`tokio::spawn`"),
        "inline code missing in HTML restore"
    );
    assert!(
        restored_html.text.contains("限流器"),
        "glossary term missing in HTML restore"
    );

    // Missing token detection.
    let dropped = restore(&masked_opaque, "translation dropped everything");
    assert!(
        !dropped.missing_tokens.is_empty(),
        "missing tokens must be reported"
    );
}

// 11. OpenAI batch JSON parsing + mismatch fallback + glossary prompt injection.
#[tokio::test]
async fn test_openai_batch_json_fallback_and_glossary_prompt() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_glossary = Arc::new(Mutex::new(false));
    let calls_clone = Arc::clone(&calls);
    let saw_glossary_clone = Arc::clone(&saw_glossary);

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().unwrap();
            let sys = body["messages"][0]["content"].as_str().unwrap_or_default();
            if sys.contains("rate limiter") && sys.contains("限流器") {
                *saw_glossary_clone.lock().unwrap() = true;
            }
            let n = calls_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Deliberate length mismatch on batch call to trigger single-item fallback.
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{ "message": { "content": r#"{"translations":["only-one"]}"# } }]
                }))
            } else {
                let user_text = body["messages"][1]["content"].as_str().unwrap_or("[]");
                let items: Vec<String> = serde_json::from_str(user_text).unwrap_or_default();
                let resp_content =
                    json!({ "translations": [format!("译:{}", items[0])] }).to_string();
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{ "message": { "content": resp_content } }]
                }))
            }
        })
        .mount(&srv)
        .await;

    let mut terms = BTreeMap::new();
    terms.insert("rate limiter".to_owned(), "限流器".to_owned());
    let cfg = RuntimeConfig {
        providers: vec![openai_cfg("openai", &srv.uri(), Some("sk-test"))],
        circuit_breaker: deterministic_cb(),
        glossary: GlossaryConfig {
            enabled: true,
            use_builtin_tech_terms: true,
            do_not_translate: Vec::new(),
            terms,
        },
        ..RuntimeConfig::default()
    };

    let engine = TranslationEngine::new(cfg, Arc::new(NoopStore)).unwrap();
    let res = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["rate limiter".to_owned(), "cache hit".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Enabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("batch fallback should succeed");

    assert_eq!(res.items.len(), 2, "expected 2 translated items");
    assert!(
        *saw_glossary.lock().unwrap(),
        "openai system prompt must inject matched glossary terms"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "expected 1 mismatched batch call + 2 single-item fallback calls"
    );
    assert!(
        res.items[0].text.starts_with("译:"),
        "expected fallback translation prefix, got {:?}",
        res.items[0].text
    );

    // Ensure non-localhost OpenAI without api_key reports clear Config error.
    let missing_key_cfg = openai_cfg("deepseek", "https://api.deepseek.com/v1", None);
    let err = rstrans_engine::build_provider(&missing_key_cfg, &RuntimeConfig::default().network)
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Config(_)),
        "expected Config error for missing key on non-localhost, got {err:?}"
    );
}

// 12. Language detection and target-language skip.
#[test]
fn test_language_detection_and_target_skip() {
    assert_eq!(
        detect_language("这是一个测试注释"),
        "zh",
        "should detect Chinese"
    );
    assert_eq!(
        detect_language("これはテストです"),
        "ja",
        "should detect Japanese"
    );
    assert_eq!(
        detect_language("이것은 테스트입니다"),
        "ko",
        "should detect Korean"
    );
    assert_eq!(
        detect_language("This is a Rust comment"),
        "en",
        "should detect English"
    );
    assert!(
        is_target_language("这是一段中文注释", "zh-CN"),
        "zh-CN text should be skipped when target is zh-CN"
    );
    assert!(
        !is_target_language("This is an English comment", "zh-CN"),
        "English text should not be skipped when target is zh-CN"
    );
}

// Extra: Google GET query parsing + SingleFlight dedup + update_config selective breaker reset.
#[tokio::test]
async fn test_google_single_flight_and_selective_config_reset() {
    let g_srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(40))
                .set_body_json(json!([[["你好", "hello"], ["世界", "world"]]])),
        )
        .expect(1)
        .mount(&g_srv)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let g_cfg = ProviderConfig {
        id: "google".to_owned(),
        r#type: ProviderType::Google,
        enabled: true,
        mirror: None,
        base_url: Some(g_srv.uri()),
        model: None,
        api_key_env: None,
        api_key: None,
        rate_limit: Some(fast_rl()),
        batch: None,
        timeout_ms: Some(5_000),
    };

    let clock = Arc::new(MockClock::new());
    let engine = TranslationEngine::with_clock(
        base_config(vec![g_cfg.clone()]),
        Arc::<InMemoryTestStore>::clone(&store),
        clock,
    )
    .unwrap();

    // Launch 5 identical concurrent requests — SingleFlight must coalesce into 1 HTTP call.
    let mut handles = Vec::new();
    for _ in 0..5 {
        let eng = engine.clone();
        handles.push(tokio::spawn(async move {
            translate_single(
                &eng,
                "hello world",
                Some("en"),
                Some("zh-CN"),
                SkipTargetLang::Enabled,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        }));
    }
    for h in handles {
        let item = h.await.unwrap();
        assert_eq!(item.text, "你好世界", "google should join segments");
    }
    assert_eq!(store.len(), 1, "translated entry must be cached");

    // Verify the initial 5 concurrent requests coalesced into 1 HTTP call before tripping breaker.
    assert_selective_breaker_reset(&g_srv, &engine, g_cfg).await;
}

async fn assert_selective_breaker_reset(
    g_srv: &MockServer,
    engine: &TranslationEngine,
    g_cfg: ProviderConfig,
) {
    g_srv.verify().await;
    g_srv.reset().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(g_srv)
        .await;

    let trip_err = translate_single(
        engine,
        "trigger rate limit",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("429 should trip breaker open");
    assert!(
        matches!(trip_err, EngineError::AllProvidersRateLimited { .. }),
        "expected AllProvidersRateLimited, got {trip_err:?}"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open,
        "google breaker must be Open after 429"
    );

    // Update config with unchanged URL (must keep breaker Open) vs changed URL (must reset to Closed).
    let cb_status = ProviderEnabled::from(true);
    assert!(cb_status.as_flag(), "enabled flag round-trip");

    let mut unchanged = base_config(vec![g_cfg.clone()]);
    "ja".clone_into(&mut unchanged.languages.target);
    let resets = engine
        .update_config(unchanged)
        .expect("unchanged update_config ok");
    assert!(resets.is_empty(), "unchanged provider must not reset");
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open,
        "google breaker must stay Open when URL is unchanged"
    );

    let mut changed_cfg = g_cfg;
    changed_cfg.base_url = Some("http://127.0.0.1:9".to_owned());
    let resets2 = engine
        .update_config(base_config(vec![changed_cfg]))
        .expect("changed update_config ok");
    assert_eq!(
        resets2,
        vec!["google".to_owned()],
        "changed base_url must reset provider breaker"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Closed,
        "google breaker must be Closed after base_url change"
    );
}

// Regression (P0-1): Google2 wire payload is 3D, Content-Type stays application/json+protobuf,
// and optional api_key attaches X-Goog-Api-Key.
#[tokio::test]
async fn test_google2_wire_payload_content_type_and_api_key() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .and(header("content-type", "application/json+protobuf"))
        .and(header("x-goog-api-key", "test-key"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("valid json payload");
            assert_eq!(
                body,
                json!([[["hello", "world"], "en", "zh-CN"], "wt_lib"]),
                "google2 payload must be 3D [[items, src, target], 'wt_lib']"
            );
            ResponseTemplate::new(200).set_body_json(json!([["你好", "世界"]]))
        })
        .expect(1)
        .mount(&srv)
        .await;

    let mut cfg = google2_cfg("google2", &srv.uri());
    cfg.api_key = Some("test-key".to_owned());
    let engine = TranslationEngine::new(base_config(vec![cfg]), Arc::new(NoopStore)).unwrap();

    let res = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["hello".to_owned(), "world".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("google2 batch request should succeed");
    assert_eq!(res.items[0].text, "你好", "first item mismatch");
    assert_eq!(res.items[1].text, "世界", "second item mismatch");
}

// Regression (P0-2): HtmlSpan escapes plain segments and newlines as <br>, decodes entities
// even with zero placeholders, and never double-decodes inside notranslate spans.
#[test]
fn test_html_span_escapes_angle_brackets_newlines_and_no_double_decode() {
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: false,
        ..GlossaryConfig::default()
    });

    let src = "if a < b && c > d\nnext <br> line with `&amp;`";
    let protected = protect(src, ProtectionStyle::HtmlSpan, &glossary);
    assert!(
        protected.masked.contains("&lt; b &amp;&amp; c &gt; d<br>"),
        "plain HTML specials and newlines must be escaped properly: {}",
        protected.masked
    );
    assert!(
        protected.masked.contains("&lt;br&gt;"),
        "literal <br> must be escaped so round-trip stays lossless: {}",
        protected.masked
    );
    let restored = restore(&protected, &protected.masked);
    assert_eq!(
        restored.text, src,
        "HtmlSpan round-trip must decode strictly once without double-decoding `&amp;`"
    );

    // Zero-placeholder plain text must still decode HTML entities and <br>.
    let plain_protected = protect(
        "quote \"hi\" 'ok'\nline2",
        ProtectionStyle::HtmlSpan,
        &glossary,
    );
    assert!(
        plain_protected.placeholders.is_empty(),
        "expected zero placeholders for plain text"
    );
    let restored_plain = restore(
        &plain_protected,
        "quote &quot;hi&quot; &#39;ok&#39;<br>line2",
    );
    assert_eq!(
        restored_plain.text, "quote \"hi\" 'ok'\nline2",
        "plain HtmlSpan output without placeholders must still decode entities"
    );
}

// Regression (P0-4): 401 and Config errors are never masked as AllProvidersRateLimited.
#[tokio::test]
async fn test_401_and_config_errors_not_masked_as_rate_limited() {
    let g2_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&g2_srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![
            google2_cfg("google2", &g2_srv.uri()),
            openai_cfg("deepseek", "https://api.deepseek.com/v1", None),
        ]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let err = translate_single(
        &engine,
        "hello world",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, EngineError::Config(_)),
        "Config error on fallback provider must not be masked by 429, got {err:?}"
    );

    let oai_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&oai_srv)
        .await;
    let engine_401 = TranslationEngine::new(
        base_config(vec![openai_cfg("openai", &oai_srv.uri(), Some("bad-key"))]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let err_401 = translate_single(
        &engine_401,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_401, EngineError::Unauthorized401),
        "401 must surface Unauthorized401, got {err_401:?}"
    );
}

// Regression (P1-10): Earlier completed chunks are persisted to cache even if a later chunk hits 429.
#[tokio::test]
async fn test_partial_chunk_cached_before_later_chunk_429() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(move |_: &wiremock::Request| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!([["第一块"]]))
            } else {
                ResponseTemplate::new(429)
            }
        })
        .mount(&srv)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let mut cfg = google2_cfg("google2", &srv.uri());
    cfg.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 1,
        max_chars: 1000,
    });
    let engine = TranslationEngine::new(
        base_config(vec![cfg]),
        Arc::<InMemoryTestStore>::clone(&store),
    )
    .unwrap();

    let err = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["first chunk".to_owned(), "second chunk".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::AllProvidersRateLimited { .. }),
        "second chunk 429 should fail batch, got {err:?}"
    );
    assert_eq!(
        store.len(),
        1,
        "first completed chunk must already be cached"
    );

    let hit = translate_single(
        &engine,
        "first chunk",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("cached first chunk must succeed even while breaker is Open");
    assert!(hit.from_cache, "expected cache hit for first chunk");
    assert_eq!(
        hit.text, "第一块",
        "cached first chunk translation mismatch"
    );
}

// Regression (P2-17a): Cache entries are isolated per provider_id when switching providers.
#[tokio::test]
async fn test_provider_cache_isolation_on_switch() {
    let g2_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["来自G2"]])))
        .expect(1)
        .mount(&g2_srv)
        .await;

    let oai_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": r#"{"translations":["来自LLM"]}"# } }]
        })))
        .expect(1)
        .mount(&oai_srv)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let engine = TranslationEngine::new(
        base_config(vec![google2_cfg("google2", &g2_srv.uri())]),
        store,
    )
    .unwrap();

    let first = translate_single(
        &engine,
        "hello cache",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(first.text, "来自G2", "initial google2 translation mismatch");

    engine
        .update_config(base_config(vec![openai_cfg(
            "deepseek",
            &oai_srv.uri(),
            Some("sk-test"),
        )]))
        .unwrap();
    let second = translate_single(
        &engine,
        "hello cache",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        second.text, "来自LLM",
        "switching to deepseek must not serve stale google2 cache"
    );
    assert!(!second.from_cache, "expected fresh call to deepseek");
}

// Regression (P2-16): OpenAI accepts plain text for 1-item response and Bing normalizes zh tags.
#[tokio::test]
async fn test_openai_single_item_plain_text_and_bing_zh_lang_normalization() {
    let oai_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": "纯文本译文" } }]
        })))
        .mount(&oai_srv)
        .await;

    let oai_engine = TranslationEngine::new(
        base_config(vec![openai_cfg("openai", &oai_srv.uri(), Some("sk-test"))]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let plain = translate_single(
        &oai_engine,
        "plain text",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("single-item OpenAI plain text should succeed");
    assert_eq!(plain.text, "纯文本译文", "plain text fallback mismatch");

    let bing_srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_string("jwt"))
        .mount(&bing_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .and(query_param("to", "zh-Hans"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "translations": [{ "text": "简体" }] }])),
        )
        .expect(1)
        .mount(&bing_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .and(query_param("to", "zh-Hant"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "translations": [{ "text": "繁體" }] }])),
        )
        .expect(1)
        .mount(&bing_srv)
        .await;

    let bing_engine = TranslationEngine::new(
        base_config(vec![bing_cfg("bing", &bing_srv.uri())]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let simplified = translate_single(
        &bing_engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(simplified.text, "简体", "zh-CN should normalize to zh-Hans");
    let traditional = translate_single(
        &bing_engine,
        "hello",
        Some("en"),
        Some("zh-TW"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        traditional.text, "繁體",
        "zh-TW should normalize to zh-Hant"
    );
}

// Regression (P0-5): SingleFlight WaiterGuard::drop does not cancel a newly joined waiter.
#[tokio::test]
async fn test_single_flight_cancel_join_race_safety() {
    let flight = rstrans_engine::SingleFlight::<String>::new();
    for i in 0..50 {
        let key = *blake3::hash(format!("race-{i}").as_bytes()).as_bytes();
        let f1 = flight.clone();
        let f2 = flight.clone();
        let k1 = key;
        let k2 = key;
        let c1 = CancellationToken::new();
        let c2 = CancellationToken::new();
        let c1_cancel = c1.clone();

        let t1 = tokio::spawn(async move {
            f1.execute(k1, &c1, |upstream| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if upstream.is_cancelled() {
                    Err(EngineError::Cancelled)
                } else {
                    Ok("ok".to_owned())
                }
            })
            .await
        });
        let t2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            f2.execute(k2, &c2, |_| async move { Ok("ok".to_owned()) })
                .await
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        c1_cancel.cancel();

        let _ = t1.await.unwrap();
        let r2 = t2.await.unwrap();
        assert_eq!(r2.expect("joining waiter must not be cancelled"), "ok");
    }
}

// Regression (ENG-01): Prose percentages are never masked as printf specifiers, and "%done" is ignored.
#[test]
fn test_printf_rule_ignores_prose_percentages_and_word_prefixes() {
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: false,
        ..GlossaryConfig::default()
    });
    let prose = "Save 50% of time, 100% done, 20% faster, 50% success, %done";
    let masked = protect(prose, ProtectionStyle::OpaqueToken, &glossary);
    assert!(
        masked.placeholders.is_empty(),
        "prose percentages must not match printf regex: {:?}",
        masked.placeholders
    );
    assert_eq!(
        masked.masked, prose,
        "prose must remain verbatim when no printf specifiers exist"
    );

    let real_fmt = "Loaded %d items (%s) in %.2fms";
    let fmt_masked = protect(real_fmt, ProtectionStyle::OpaqueToken, &glossary);
    assert_eq!(
        fmt_masked.placeholders.len(),
        3,
        "real printf specifiers must still be masked: {:?}",
        fmt_masked.placeholders
    );
    let restored = restore(&fmt_masked, &fmt_masked.masked);
    assert_eq!(restored.text, real_fmt, "printf round-trip mismatch");
}

// Regression (ENG-02): HTTP 200 JSON echoing "<div>captcha</div>" never falsely trips breaker.
#[tokio::test]
async fn test_json_response_mentioning_div_and_captcha_does_not_trip() {
    assert!(
        !rstrans_engine::detect_captcha_html(r#"[["<div>Please solve captcha</div>"]]"#),
        "JSON array body must not trigger CAPTCHA HTML heuristic"
    );
    assert!(
        rstrans_engine::detect_captcha_html(
            "<html><body>Our systems have detected unusual traffic</body></html>"
        ),
        "actual HTML CAPTCHA page must still be detected"
    );

    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json; charset=utf-8")
                .set_body_json(json!([["<div>验证 captcha 表单</div>"]])),
        )
        .expect(1)
        .mount(&srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![google2_cfg("google2", &srv.uri())]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let res = translate_single(
        &engine,
        "<div>verify captcha form</div>",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("JSON response containing <div> and captcha must succeed");
    assert_eq!(
        res.text, "<div>验证 captcha 表单</div>",
        "decoded text mismatch"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Closed,
        "breaker must remain Closed on JSON response"
    );
}

// Regression (ENG-03): Panicking SingleFlight task evicts key and unblocks waiters.
#[tokio::test]
async fn test_single_flight_panic_evicts_and_unblocks_waiters() {
    let flight = rstrans_engine::SingleFlight::<String>::new();
    let f1 = flight.clone();
    let f2 = flight.clone();
    let c1 = CancellationToken::new();
    let c2 = CancellationToken::new();
    let boom_key = *blake3::hash(b"boom").as_bytes();

    let t1 = tokio::spawn(async move {
        f1.execute(boom_key, &c1, |_| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            panic!("simulated task panic");
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    let r2 = f2
        .execute(boom_key, &c2, |_| async move { Ok("unused".to_owned()) })
        .await;
    let r1 = t1.await.expect("join leader task");

    assert!(
        matches!(r1, Err(EngineError::InvalidResponse(_))),
        "leader must receive error on panic instead of hanging, got {r1:?}"
    );
    assert!(
        matches!(r2, Err(EngineError::InvalidResponse(_))),
        "follower must receive error on panic instead of hanging, got {r2:?}"
    );

    // Subsequent request for the same key must run cleanly (key evicted).
    let recovered = flight
        .execute(boom_key, &CancellationToken::new(), |_| async move {
            Ok("recovered".to_owned())
        })
        .await
        .expect("key must not remain poisoned after panic");
    assert_eq!(recovered, "recovered", "expected fresh recovery");
}

// Regression (ENG-04): OpenAI rejects userinfo-spoofed URLs lacking API key.
#[test]
fn test_openai_rejects_userinfo_spoofed_localhost_url() {
    let spoofed = openai_cfg("spoof", "http://127.0.0.1:8080@evil.com/v1", None);
    let err = rstrans_engine::build_provider(&spoofed, &RuntimeConfig::default().network)
        .expect_err("userinfo-spoofed URL must not bypass API key requirement");
    assert!(
        matches!(err, EngineError::Config(_)),
        "expected Config error, got {err:?}"
    );

    let spoofed_name = openai_cfg("spoof2", "http://localhost:@evil.com/v1", None);
    assert!(
        rstrans_engine::build_provider(&spoofed_name, &RuntimeConfig::default().network).is_err(),
        "localhost:@evil.com must not bypass API key requirement"
    );

    let valid_local = openai_cfg("local", "http://127.0.0.2:11434/v1?foo=bar", None);
    assert!(
        rstrans_engine::build_provider(&valid_local, &RuntimeConfig::default().network).is_ok(),
        "127.0.0.2 loopback with query should not require API key"
    );
}

// Regression (ENG-05): Unrelated update_config preserves provider RateLimiter pacing state.
#[tokio::test]
async fn test_update_config_preserves_rate_limiter_state() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["译"]])))
        .mount(&srv)
        .await;

    let mut cfg = google2_cfg("google2", &srv.uri());
    cfg.rate_limit = Some(RateLimitConfig {
        max_concurrency: 1,
        requests_per_sec: 1.0,
        burst: 1,
    });
    let engine =
        TranslationEngine::new(base_config(vec![cfg.clone()]), Arc::new(NoopStore)).unwrap();

    // First call consumes the single burst token.
    let _ = translate_single(
        &engine,
        "one",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // Unrelated language update must NOT replenish the burst token.
    let mut updated = base_config(vec![cfg]);
    updated.languages.target = "ja".to_owned();
    let resets = engine.update_config(updated).unwrap();
    assert!(resets.is_empty(), "unchanged provider must not reset");

    let started = Instant::now();
    let _ = translate_single(
        &engine,
        "two",
        Some("en"),
        Some("ja"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(700),
        "second call must wait for preserved GCRA limiter instead of getting a fresh burst ({:?})",
        started.elapsed()
    );
}

// Regression (ENG-06): Concurrent 429 burst does not escalate consecutive_trips,
// and stale ProbeGuard after reset() is ignored.
#[test]
fn test_circuit_epoch_prevents_burst_escalation_and_stale_probe() {
    let clock = Arc::new(MockClock::new());
    let cb = CircuitBreaker::with_clock(deterministic_cb(), Arc::<MockClock>::clone(&clock));

    let p1 = cb.acquire().unwrap();
    let p2 = cb.acquire().unwrap();
    let p3 = cb.acquire().unwrap();
    p1.record_failure(&cb, TripReason::RateLimited429, None, None);
    p2.record_failure(&cb, TripReason::RateLimited429, None, None);
    p3.record_failure(&cb, TripReason::RateLimited429, None, None);

    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Open,
        "must be Open"
    );
    assert_eq!(
        cb.consecutive_trips(),
        1,
        "concurrent failures from same Closed epoch must only count as 1 trip"
    );
    assert_eq!(cb.retry_after_secs(), Some(30), "cooldown must stay at 30s");

    // Stale probe finishing after manual reset() must not re-open breaker.
    clock.advance(Duration::from_secs(31));
    let stale_probe = cb.acquire().expect("should acquire HalfOpen probe");
    cb.reset();
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Closed,
        "reset must close breaker"
    );
    stale_probe.record_failure(&cb, TripReason::RateLimited429, None, None);
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Closed,
        "stale probe failure after reset() must be ignored"
    );
}

// Regression (ENG-07): 4xx client errors (400/413/414) never trip circuit breaker.
#[test]
fn test_4xx_client_errors_do_not_trip_circuit() {
    for status in [400u16, 404, 413, 414, 422] {
        let err = EngineError::HttpStatus {
            status,
            body: "client error".to_owned(),
        };
        assert_eq!(
            err.trips_circuit(),
            None,
            "HTTP {status} must not trip circuit breaker"
        );
    }
    assert_eq!(
        EngineError::HttpStatus {
            status: 408,
            body: "timeout".to_owned(),
        }
        .trips_circuit(),
        Some(TripReason::ConsecutiveFailures),
        "HTTP 408 should count as transient failure"
    );
    assert!(
        !EngineError::HttpStatus {
            status: 501,
            body: "not impl".to_owned(),
        }
        .is_retryable(),
        "HTTP 501 must not be retried"
    );
}

// Regression (ENG-08): Store read errors degrade gracefully to cache misses.
#[tokio::test]
async fn test_store_get_batch_error_degrades_gracefully() {
    #[derive(Debug)]
    struct FailingReadStore;
    impl TranslationStore for FailingReadStore {
        fn get_batch<'a>(
            &'a self,
            _keys: &'a [rstrans_engine::StoreKeyRef<'a>],
        ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
            Box::pin(async { Err(EngineError::Store("disk busy".to_owned())) })
        }
        fn put_batch(&self, _entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["降级成功"]])))
        .expect(1)
        .mount(&srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![google2_cfg("google2", &srv.uri())]),
        Arc::new(FailingReadStore),
    )
    .unwrap();
    let res = translate_single(
        &engine,
        "fallback works",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("cache read failure must fall through to live provider");
    assert_eq!(res.text, "降级成功", "live translation mismatch");
}

// Regression (ENG-10): OpenAI rejects empty and malformed JSON single-item responses.
#[tokio::test]
async fn test_openai_rejects_empty_and_malformed_json_responses() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let n = calls_c.fetch_add(1, Ordering::SeqCst);
            let content = if n == 0 {
                r#"{"error":"bad model"}"#
            } else {
                "```\n```"
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": content } }]
            }))
        })
        .mount(&srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![openai_cfg("openai", &srv.uri(), Some("sk-test"))]),
        Arc::new(NoopStore),
    )
    .unwrap();

    let err1 = translate_single(
        &engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err1, EngineError::InvalidResponse(_)),
        "malformed JSON object must be rejected, got {err1:?}"
    );

    let err2 = translate_single(
        &engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err2, EngineError::InvalidResponse(_)),
        "empty code fence must be rejected, got {err2:?}"
    );
}

// Regression (ENG-11): Google rejects non-string malformed segment arrays.
#[tokio::test]
async fn test_google_rejects_empty_non_string_segments() {
    let srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([[[null, "hello"]]])))
        .mount(&srv)
        .await;

    let g = ProviderConfig {
        id: "g".to_owned(),
        r#type: ProviderType::Google,
        enabled: true,
        mirror: None,
        base_url: Some(srv.uri()),
        model: None,
        api_key_env: None,
        api_key: None,
        rate_limit: Some(fast_rl()),
        batch: None,
        timeout_ms: Some(5_000),
    };
    let engine = TranslationEngine::new(base_config(vec![g]), Arc::new(NoopStore)).unwrap();
    let err = translate_single(
        &engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, EngineError::InvalidResponse(_)),
        "malformed google segments must error instead of caching empty string, got {err:?}"
    );
}

// Regression (ENG-12): Bing checks CAPTCHA before 401 refresh.
#[tokio::test]
async fn test_bing_401_captcha_trips_without_auth_retry() {
    let srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_string("jwt"))
        .expect(1)
        .mount(&srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("content-type", "text/html")
                .set_body_string("<html><body>recaptcha challenge</body></html>"),
        )
        .expect(1)
        .mount(&srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![bing_cfg("bing", &srv.uri())]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let err = translate_single(
        &engine,
        "hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            EngineError::AllProvidersRateLimited {
                next_retry_after_secs: 60
            }
        ),
        "401 CAPTCHA must trip immediately with 60s CAPTCHA cooldown, got {err:?}"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open,
        "bing breaker must be Open after 401 CAPTCHA"
    );
}

// Regression (ENG-13): Google2 parses nested 2-item [[["t1","s1"],["t2","s2"]]] shape.
#[tokio::test]
async fn test_google2_parses_nested_multi_item_arrays() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([[["你好", "hello"], ["世界", "world"]]])),
        )
        .mount(&srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![google2_cfg("google2", &srv.uri())]),
        Arc::new(NoopStore),
    )
    .unwrap();
    let res = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["hello".to_owned(), "world".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("nested 2-item google2 response must parse");
    assert_eq!(res.items[0].text, "你好", "first item mismatch");
    assert_eq!(res.items[1].text, "世界", "second item mismatch");
}

// Regression (ENG-14 + ENG-15 + ENG-22): URL punctuation trimming, CRLF round-trip,
// tolerant "__ rst 0 __" restore, Unicode glossary case-insensitivity, and DNT casing preservation.
#[test]
fn test_protect_url_crlf_tolerant_token_and_unicode_glossary() {
    let mut terms = BTreeMap::new();
    terms.insert("Café".to_owned(), "咖啡馆".to_owned());
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: true,
        do_not_translate: vec!["borrow checker".to_owned()],
        terms,
    });

    let src = "See https://en.wikipedia.org/wiki/Rust_(programming_language). Also visit a café and Borrow Checker!\r\n```rust\r\nlet a = 1;\r\n```";
    let masked_opaque = protect(src, ProtectionStyle::OpaqueToken, &glossary);
    assert!(
        !masked_opaque
            .placeholders
            .iter()
            .any(|p| p.original.ends_with('.')),
        "trailing period must not be swallowed into URL placeholder: {:?}",
        masked_opaque.placeholders
    );
    assert!(
        masked_opaque
            .placeholders
            .iter()
            .any(|p| p.original == "https://en.wikipedia.org/wiki/Rust_(programming_language)"),
        "balanced parentheses in URL must be preserved: {:?}",
        masked_opaque.placeholders
    );
    assert!(
        masked_opaque
            .placeholders
            .iter()
            .any(|p| p.replacement == "咖啡馆"),
        "Unicode glossary term Café must match café case-insensitively: {:?}",
        masked_opaque.placeholders
    );
    assert!(
        masked_opaque
            .placeholders
            .iter()
            .any(|p| p.replacement == "Borrow Checker"),
        "DNT term must preserve matched source casing: {:?}",
        masked_opaque.placeholders
    );

    // Tolerant restore handles whitespace between prefix and index ("__ rst 0 __").
    let simple = protect("use `foo`", ProtectionStyle::OpaqueToken, &glossary);
    let restored_ws = restore(&simple, "使用 __ rst 0 __");
    assert_eq!(restored_ws.text, "使用 `foo`", "tolerant restore mismatch");
    assert!(
        restored_ws.missing_tokens.is_empty(),
        "no tokens should be missing after tolerant restore"
    );

    // HtmlSpan CRLF code block must round-trip with no false missing_tokens.
    let masked_html = protect(src, ProtectionStyle::HtmlSpan, &glossary);
    let restored_html = restore(&masked_html, &masked_html.masked);
    assert!(
        restored_html.missing_tokens.is_empty(),
        "CRLF code block must not produce false missing tokens: {:?}",
        restored_html.missing_tokens
    );
    assert!(
        restored_html.text.contains("```rust\r\nlet a = 1;\r\n```"),
        "CRLF inside protected code block must be preserved: {:?}",
        restored_html.text
    );
}

// Regression (ENG-16): Greek/Thai/Hebrew guard on "en", kana integer-division fix,
// mixed CJK comment threshold, and Vietnamese Latin Extended coverage.
#[test]
fn test_language_detection_edge_cases() {
    assert!(
        !is_target_language("hello αβγδ", "en"),
        "mixed English + Greek must not be classified as pure English"
    );
    assert_eq!(
        detect_language("a a a あ"),
        "en",
        "3 Latin vs 1 Kana must detect as en, not ja"
    );
    assert!(
        !is_target_language("Fetch 用户信息", "zh-CN"),
        "mixed English-dominant comment with <50% CJK must not be skipped for zh-CN"
    );
    assert_eq!(
        detect_language("Cập nhật trạng thái"),
        "en",
        "Vietnamese Latin Extended text should detect as Latin/en"
    );
}

// Regression (ENG-20): HTTP-date Retry-After parsing and sub-second RateLimited429 display.
#[test]
fn test_retry_after_http_date_and_subsecond_display() {
    let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    // 1_700_000_000 is 2023-11-14 22:13:20 GMT; +90s is 22:14:50 GMT.
    let parsed =
        rstrans_engine::circuit::parse_retry_after_at("Tue, 14 Nov 2023 22:14:50 GMT", now);
    assert_eq!(
        parsed,
        Some(Duration::from_secs(90)),
        "IMF-fixdate Retry-After should parse to 90s delta"
    );

    let err = EngineError::RateLimited429 {
        retry_after: Some(Duration::from_millis(500)),
    };
    assert!(
        err.to_string().contains("1s"),
        "sub-second Retry-After should display rounded up to 1s, got {err}"
    );
}

// Regression (ENG-19 + C-03): StoreKey length-prefixing includes provider_fingerprint and mode.
#[test]
fn test_store_key_isolates_fingerprint_and_mode() {
    let base = StoreKey {
        provider_id: "openai".to_owned(),
        provider_fingerprint: "fp-model-a".to_owned(),
        text: "hello".to_owned(),
        source_lang: "en".to_owned(),
        target_lang: "zh-CN".to_owned(),
        glossary_hash: "glos".to_owned(),
        mode: rstrans_engine::TranslateMode::Standard,
    };
    let mut other_fp = base.clone();
    other_fp.provider_fingerprint = "fp-model-b".to_owned();
    let mut diff_case = base.clone();
    diff_case.target_lang = " zh-cn ".to_owned();

    assert_ne!(
        base.blake3_hex(),
        other_fp.blake3_hex(),
        "different provider_fingerprint must yield distinct cache key"
    );
    assert_eq!(
        base.blake3_hex(),
        diff_case.blake3_hex(),
        "language tag whitespace/case must normalize identically"
    );
}

// Regression (ENG-18): GCRA rate limiter reserves monotonically and refunds on cancel.
#[tokio::test]
async fn test_rate_limiter_gcra_fifo_and_cancel_refund() {
    let clock = Arc::new(MockClock::new());
    let limiter = rstrans_engine::RateLimiter::with_clock(
        &RateLimitConfig {
            max_concurrency: 2,
            requests_per_sec: 1.0,
            burst: 1,
        },
        Arc::<MockClock>::clone(&clock),
    );
    let p1 = limiter
        .acquire(&CancellationToken::new())
        .await
        .expect("first burst slot should be immediate");
    let wait_after_first = limiter.next_wait_estimate();
    assert!(
        wait_after_first >= Duration::from_millis(900),
        "second request should wait ~1s after burst consumed, got {wait_after_first:?}"
    );
    drop(p1);

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let l2 = limiter.clone();
    let waiter = tokio::spawn(async move { l2.acquire(&cancel).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel_trigger.cancel();
    let err = waiter.await.unwrap().expect_err("cancelled waiter errors");
    assert!(
        matches!(err, EngineError::Cancelled),
        "expected Cancelled, got {err:?}"
    );
    let wait_after_refund = limiter.next_wait_estimate();
    assert!(
        wait_after_refund <= Duration::from_millis(1100),
        "cancelled reservation must be refunded so TAT does not drift, got {wait_after_refund:?}"
    );
}

// Regression (ENG-19): glossary hash is length-prefixed and collision-free.
#[test]
fn test_glossary_hash_is_length_prefixed() {
    let mut t1 = BTreeMap::new();
    t1.insert("a=b".to_owned(), "c".to_owned());
    let mut t2 = BTreeMap::new();
    t2.insert("a".to_owned(), "b=c".to_owned());
    let g1 = Glossary::from_config(&GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: false,
        do_not_translate: Vec::new(),
        terms: t1,
    });
    let g2 = Glossary::from_config(&GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: false,
        do_not_translate: Vec::new(),
        terms: t2,
    });
    assert_ne!(
        g1.hash(),
        g2.hash(),
        "length-prefixed glossary hash must distinguish a=b->c from a->b=c"
    );
}

// Regression: Google2 must send the public Website Translator X-Goog-Api-Key by default
// so translate-pa.googleapis.com does not reject unconfigured callers with HTTP 403.
#[tokio::test]
async fn test_google2_requires_explicit_api_key() {
    let err_none = rstrans_engine::providers::google2::Google2Provider::new(
        "google2".to_owned(),
        "https://translate-pa.googleapis.com",
        None,
        None,
        5_000,
    )
    .expect_err("google2 without API key must fail");
    assert!(matches!(err_none, EngineError::Config(_)));

    let err_blank = rstrans_engine::providers::google2::Google2Provider::new(
        "google2".to_owned(),
        "https://translate-pa.googleapis.com",
        Some("   ".to_owned()),
        None,
        5_000,
    )
    .expect_err("google2 with blank API key must fail");
    assert!(matches!(err_blank, EngineError::Config(_)));

    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .and(header("x-goog-api-key", "user-explicit-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["你好"]])))
        .expect(1)
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::google2::Google2Provider::new(
        "google2".to_owned(),
        &srv.uri(),
        Some("user-explicit-key".to_owned()),
        None,
        5_000,
    )
    .expect("google2 with explicit API key should build");

    let translated = provider
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::providers::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("google2 explicit API key request should succeed");
    assert_eq!(translated, vec!["你好".to_owned()]);
}

#[tokio::test]
async fn test_google_falls_back_to_clients5_on_captcha() {
    let gtx_srv = MockServer::start().await;
    let c5_srv = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/html")
                .set_body_string("<html><form>unusual traffic recaptcha</form></html>"),
        )
        .expect(2)
        .mount(&gtx_srv)
        .await;

    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .and(query_param("client", "dict-chrome-ex"))
        .and(query_param("sl", "auto"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["你好世界", "en"]])))
        .expect(1)
        .mount(&c5_srv)
        .await;

    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .and(query_param("client", "dict-chrome-ex"))
        .and(query_param("sl", "en"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(["你好世界"])))
        .expect(1)
        .mount(&c5_srv)
        .await;

    let provider = rstrans_engine::providers::google::GoogleProvider::with_fallback(
        "google".to_owned(),
        &gtx_srv.uri(),
        Some(&c5_srv.uri()),
        None,
        5_000,
    )
    .expect("google provider should build");

    let auto_out = provider
        .translate_batch(
            &["Hello world"],
            "auto",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("clients5 fallback should succeed for auto source");
    assert_eq!(
        auto_out,
        vec!["你好世界".to_owned()],
        "auto translation mismatch"
    );

    let en_out = provider
        .translate_batch(
            &["Hello world"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("clients5 fallback should succeed for explicit source");
    assert_eq!(
        en_out,
        vec!["你好世界".to_owned()],
        "en translation mismatch"
    );
}

// Regression: Default Bing WebV3 flow fetches IG/IID/abuse tokens from /translator,
// posts to /ttranslatev3, and refreshes once when statusCode 401 is returned.
#[tokio::test]
async fn test_bing_web_v3_auth_extract_translate_and_refresh() {
    let srv = MockServer::start().await;
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits_clone = Arc::clone(&auth_hits);

    Mock::given(method("GET"))
        .and(path("/translator"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = auth_hits_clone.fetch_add(1, Ordering::SeqCst);
            let tok = if n == 0 { "tok-initial" } else { "tok-fresh" };
            let html = format!(
                r#"<html><script>var _G={{IG:"ABC123"}};var params_AbusePreventionHelper = [1700000000000,"{tok}",3600000];</script><div data-iid="translator.5023"></div></html>"#
            );
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/html")
                .set_body_string(html)
        })
        .expect(2)
        .mount(&srv)
        .await;

    Mock::given(method("POST"))
        .and(path("/ttranslatev3"))
        .and(query_param("isVertical", "1"))
        .and(query_param("IG", "ABC123"))
        .respond_with(|req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body);
            if body.contains("token=tok-initial") {
                ResponseTemplate::new(200).set_body_json(json!({"statusCode": 401}))
            } else {
                assert!(
                    body.contains("token=tok-fresh"),
                    "expected refreshed token in body: {body}"
                );
                assert!(
                    body.contains("to=zh-Hans"),
                    "expected zh-Hans target in body: {body}"
                );
                ResponseTemplate::new(200).set_body_json(
                    json!([{"translations": [{"text": "你好，世界", "to": "zh-Hans"}]}]),
                )
            }
        })
        .expect(2)
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::bing::BingProvider::with_web_url(
        "bing".to_owned(),
        format!("{}/translator", srv.uri()),
        None,
        5_000,
    )
    .expect("bing web v3 provider should build");

    let out = provider
        .translate_batch(
            &["Hello world"],
            "auto",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("bing web v3 should refresh token and translate");
    assert_eq!(
        out,
        vec!["你好，世界".to_owned()],
        "bing web v3 translation mismatch"
    );
    assert_eq!(
        auth_hits.load(Ordering::SeqCst),
        2,
        "expected initial + 1 refresh auth fetch"
    );
}

#[test]
fn test_glossary_regex_boundaries_and_precedence() {
    let mut terms = BTreeMap::new();
    terms.insert("API".to_owned(), "接口".to_owned());
    terms.insert("borrow".to_owned(), "借用".to_owned());
    terms.insert("borrow checker".to_owned(), "借用检查器".to_owned());
    terms.insert("Café".to_owned(), "咖啡馆".to_owned());
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: true,
        do_not_translate: vec!["C++".to_owned()],
        terms,
    });

    // Word boundary rejects embedded matches while matching standalone tokens and punctuation terms.
    let boundary = protect(
        "myAPI and foo_API stay plain, while Node.js and C++ match",
        ProtectionStyle::OpaqueToken,
        &glossary,
    );
    assert!(
        boundary.masked.contains("myAPI"),
        "myAPI must not match API: {}",
        boundary.masked
    );
    assert!(
        boundary.masked.contains("foo_API"),
        "foo_API must not match API: {}",
        boundary.masked
    );
    assert!(
        boundary
            .placeholders
            .iter()
            .any(|p| p.original == "Node.js" && p.replacement == "Node.js"),
        "Node.js should match DNT: {:?}",
        boundary.placeholders
    );
    assert!(
        boundary
            .placeholders
            .iter()
            .any(|p| p.original == "C++" && p.replacement == "C++"),
        "C++ should match DNT: {:?}",
        boundary.placeholders
    );

    // Explicit terms override built-in DNT (API -> 接口 beats built-in DNT API).
    let override_case = protect("Call the API now", ProtectionStyle::OpaqueToken, &glossary);
    let restored_override = restore(&override_case, &override_case.masked);
    assert_eq!(
        restored_override.text, "Call the 接口 now",
        "explicit term override must beat built-in DNT"
    );

    // Multi-word term beats shorter overlapping term.
    let multi = protect(
        "The borrow checker validates references",
        ProtectionStyle::OpaqueToken,
        &glossary,
    );
    let restored_multi = restore(&multi, &multi.masked);
    assert_eq!(
        restored_multi.text, "The 借用检查器 validates references",
        "multi-word term must beat shorter term"
    );

    // Unicode case-insensitive match maps to target override.
    let unicode = protect(
        "Visit a café today",
        ProtectionStyle::OpaqueToken,
        &glossary,
    );
    let restored_unicode = restore(&unicode, &unicode.masked);
    assert_eq!(
        restored_unicode.text, "Visit a 咖啡馆 today",
        "Unicode term Café should match café case-insensitively"
    );

    // Glossary match_terms/match_dnt respect boundaries via precompiled regex.
    assert!(
        glossary.match_dnt("myAPI foo_API").is_empty(),
        "match_dnt must not match API inside identifiers"
    );
    assert!(
        glossary.match_terms("myAPI foo_API").is_empty(),
        "match_terms must not match API inside identifiers"
    );
    assert_eq!(
        glossary.match_terms("call API and café"),
        vec![("Café", "咖啡馆"), ("API", "接口")],
        "match_terms should return matched overrides ordered longest-first"
    );
}

#[tokio::test]
async fn test_bing_web_status_400_and_403_do_not_refresh_or_misclassify() {
    let srv = MockServer::start().await;
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits_clone = Arc::clone(&auth_hits);

    Mock::given(method("GET"))
        .and(path("/translator"))
        .respond_with(move |_req: &wiremock::Request| {
            auth_hits_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/html")
                .set_body_string(
                    r#"<html><script>var _G={IG:"IG1"};var params_AbusePreventionHelper = [1700000000000,"tok1",3600000];</script><div data-iid="translator.5023"></div></html>"#,
                )
        })
        .expect(1)
        .mount(&srv)
        .await;

    Mock::given(method("POST"))
        .and(path("/ttranslatev3"))
        .respond_with(|req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body);
            if body.contains("bad-request") {
                ResponseTemplate::new(200).set_body_json(json!({"statusCode": 400}))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({"statusCode": 403}))
            }
        })
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::bing::BingProvider::with_web_url(
        "bing".to_owned(),
        format!("{}/translator", srv.uri()),
        None,
        5_000,
    )
    .expect("build bing provider");

    let err400 = provider
        .translate_batch(
            &["bad-request"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("statusCode 400 must fail");
    assert!(
        matches!(err400, EngineError::HttpStatus { status: 400, .. }),
        "expected HttpStatus(400), got {err400:?}"
    );
    assert!(
        err400.trips_circuit().is_none(),
        "statusCode 400 must not trip circuit breaker"
    );

    let err403 = provider
        .translate_batch(
            &["forbidden"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("statusCode 403 must fail");
    assert!(
        matches!(err403, EngineError::QuotaForbidden403),
        "expected QuotaForbidden403, got {err403:?}"
    );
    assert_eq!(
        auth_hits.load(Ordering::SeqCst),
        1,
        "neither 400 nor 403 should refetch /translator"
    );
}

#[tokio::test]
async fn test_openai_reasoning_model_and_400_minimal_fallback() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            let payload: serde_json::Value =
                serde_json::from_slice(&req.body).expect("valid request JSON");
            if payload["model"] == "o3-mini" {
                assert!(
                    payload.get("temperature").is_none()
                        && payload.get("response_format").is_none(),
                    "reasoning model must omit temperature and response_format: {payload}"
                );
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {"content": r#"{"translations":["你好"]}"#}}]
                }))
            } else if payload.get("response_format").is_some() {
                ResponseTemplate::new(400).set_body_string("unsupported parameter: response_format")
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {"content": r#"{"translations":["世界"]}"#}}]
                }))
            }
        })
        .mount(&srv)
        .await;

    let reasoning_cfg = ProviderConfig {
        id: "r1".to_owned(),
        r#type: ProviderType::OpenaiCompatible,
        enabled: true,
        mirror: None,
        base_url: Some(format!("{}/v1", srv.uri())),
        model: Some("o3-mini".to_owned()),
        api_key: Some("sk-test".to_owned()),
        api_key_env: None,
        timeout_ms: None,
        rate_limit: None,
        batch: None,
    };
    let reasoning =
        rstrans_engine::providers::openai::OpenAiProvider::from_config(&reasoning_cfg, None, 5_000)
            .expect("build reasoning provider");
    let res1 = reasoning
        .translate_batch(
            &["Hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("reasoning model succeeds");
    assert_eq!(res1, vec!["你好"], "reasoning translation mismatch");

    let mut fallback_cfg = reasoning_cfg;
    fallback_cfg.model = Some("custom-model".to_owned());
    let fallback =
        rstrans_engine::providers::openai::OpenAiProvider::from_config(&fallback_cfg, None, 5_000)
            .expect("build fallback provider");
    let res2 = fallback
        .translate_batch(
            &["World"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("400 param rejection retries minimal payload");
    assert_eq!(res2, vec!["世界"], "fallback translation mismatch");
}

#[tokio::test]
async fn test_store_key_normalizes_bcp47_underscore_and_case() {
    let k1 = StoreKey {
        provider_id: "g".to_owned(),
        provider_fingerprint: "fp".to_owned(),
        text: "hello".to_owned(),
        source_lang: "en".to_owned(),
        target_lang: "zh-CN".to_owned(),
        glossary_hash: "gh".to_owned(),
        mode: rstrans_engine::TranslateMode::Standard,
    };
    let mut k2 = k1.clone();
    k2.target_lang = " ZH_cn ".to_owned();
    assert_eq!(
        k1.blake3_hex(),
        k2.blake3_hex(),
        "zh-CN and zh_cn must produce identical StoreKey digests"
    );
}

#[tokio::test]
async fn test_google_fallback_chain_continues_past_at_500_and_preserves_retry_after() {
    let gtx_srv = MockServer::start().await;
    let c5_srv = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "45"))
        .mount(&gtx_srv)
        .await;

    Mock::given(method("POST"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "at"))
        .respond_with(ResponseTemplate::new(500).set_body_string("upstream error"))
        .mount(&gtx_srv)
        .await;

    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .and(query_param("client", "dict-chrome-ex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(["兜底成功"])))
        .mount(&c5_srv)
        .await;

    let provider = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google".to_owned(),
        &gtx_srv.uri(),
        Some(&c5_srv.uri()),
        None,
        5_000,
    )
    .expect("build google provider");
    let ok = provider
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("clients5 fallback must run after at 500");
    assert_eq!(
        ok,
        vec!["兜底成功"],
        "clients5 fallback translation mismatch"
    );

    let c5_429_srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .and(query_param("client", "dict-chrome-ex"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&c5_429_srv)
        .await;

    let provider_retry = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google".to_owned(),
        &gtx_srv.uri(),
        Some(&c5_429_srv.uri()),
        None,
        5_000,
    )
    .expect("build google provider for retry_after");
    let err = provider_retry
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("all google fallbacks failed");
    assert!(
        matches!(
            err,
            EngineError::RateLimited429 {
                retry_after: Some(d)
            } if d == Duration::from_secs(45)
        ),
        "expected gtx Retry-After(45s) preserved, got {err:?}"
    );
}

#[test]
fn test_is_target_language_ignores_doc_tags_inline_code_and_urls() {
    let doxygen_zh = "@brief 获取物品的估计数量\n\n@param item 要查找的项目\n@return 估计计数";
    assert!(
        is_target_language(doxygen_zh, "zh-CN"),
        "Chinese Doxygen block with @brief/@param/@return must be detected as zh-CN"
    );
    assert_eq!(detect_language(doxygen_zh), "zh");

    let doxygen_en = "@brief Resets the sketch to initial empty state\n@param item target item";
    assert!(
        !is_target_language(doxygen_en, "zh-CN"),
        "English Doxygen block must not be skipped for zh-CN"
    );
    assert_eq!(detect_language(doxygen_en), "en");

    let doxygen_dir_cjk_colon = "@param[in,out] item：要查找的项目";
    assert!(
        is_target_language(doxygen_dir_cjk_colon, "zh-CN"),
        "Doxygen direction modifier and full-width CJK colon must still detect as zh-CN"
    );

    let jsdoc_zh = "@param {string} [userName] 用户名\n@returns {boolean} 是否有效";
    assert!(
        is_target_language(jsdoc_zh, "zh-CN"),
        "JSDoc typed params with Chinese descriptions must be detected as zh-CN"
    );

    let backticks_and_url = "使用 `HashMap::insert` 和 `Option::unwrap_or_default` 更新缓存，详见 [文档](https://doc.rust-lang.org/std/collections/struct.HashMap.html)";
    assert!(
        is_target_language(backticks_and_url, "zh-CN"),
        "inline code spans and URLs must not skew Chinese script ratio"
    );

    assert!(
        !is_target_language("Fetch 用户信息", "zh-CN"),
        "genuine mixed English-Chinese prose must still be translated"
    );
    assert!(
        is_target_language(
            "参见https://example.com/very/long/english/path，这里说明核心逻辑",
            "zh-CN"
        ),
        "URL adjacent to CJK text and full-width punctuation must not swallow Chinese prose"
    );
    assert!(
        !is_target_language(
            "See https://example.com/docs，说明如下 but mostly English words here for check",
            "zh-CN"
        ),
        "English-dominant prose after CJK-terminated URL must still be translated"
    );
    assert_eq!(
        detect_language("`hello world`"),
        "en",
        "pure inline-code text should fall back to raw script detection"
    );
}

// --- Additional Regression Tests ---

// 1. Concurrent Closed success + 429 must still trip circuit breaker Open.
#[test]
fn test_concurrent_closed_success_does_not_swallow_429_trip() {
    let clock = Arc::new(MockClock::new());
    let cb = CircuitBreaker::with_clock(deterministic_cb(), clock);

    let p1 = cb.acquire().expect("permit 1 in Closed");
    let p2 = cb.acquire().expect("permit 2 in Closed");
    // p1 completes successfully while p2 is still in flight; Closed epoch must NOT bump.
    p1.record_success(&cb);
    let transition = p2.record_failure(&cb, TripReason::RateLimited429, None, None);
    assert_eq!(
        transition,
        rstrans_engine::Transition::Changed(CircuitBreakerStateKind::Open),
        "in-flight 429 in Closed state must still trip breaker Open after a concurrent success"
    );
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Open,
        "breaker must be Open after p2 records 429"
    );

    // Explicit reset must STILL bump epoch even from Closed so stale permits are ignored.
    cb.reset();
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Closed,
        "breaker should be Closed after reset"
    );
    let pre_reset = cb.acquire().expect("permit before reset");
    cb.reset();
    let stale_transition = pre_reset.record_failure(&cb, TripReason::RateLimited429, None, None);
    assert_eq!(
        stale_transition,
        rstrans_engine::Transition::Unchanged,
        "pre-reset permit must be ignored after explicit reset"
    );
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Closed,
        "breaker must remain Closed after stale pre-reset failure"
    );
}

// 2. Adversarial Retry-After HTTP dates and extreme cooldown config must never panic.
#[test]
fn test_adversarial_retry_after_and_extreme_cooldown_no_panic() {
    use rstrans_engine::circuit::parse_retry_after_at;
    let base = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    for bad in [
        "Sun, 01 Jan 99999999999 00:00:00 GMT",
        "Sun, -5 Jan 2030 00:00:00 GMT",
        "Sun, +1 Jan 2030 00:00:00 GMT",
        "Sun, 01 Jan 1969 00:00:00 GMT",
        "Sun, 29 Feb 2025 00:00:00 GMT", // non-leap year
        "Sun, 01 Jan 2030 25:00:00 GMT",
    ] {
        assert!(
            parse_retry_after_at(bad, base).is_none(),
            "adversarial Retry-After {bad:?} must return None without panicking"
        );
    }

    // Valid RFC 850 (2094), asctime (future), and leap day Feb 29 2024.
    assert!(
        parse_retry_after_at("Sunday, 06-Nov-44 08:49:37 GMT", base).is_some(),
        "valid future RFC 850 date should parse"
    );
    assert!(
        parse_retry_after_at("Sun Nov  6 08:49:37 2033", base).is_some(),
        "valid future asctime date should parse"
    );
    let pre_leap = std::time::UNIX_EPOCH + Duration::from_secs(1_709_160_000); // 2024-02-28
    assert!(
        parse_retry_after_at("Thu, 29 Feb 2024 12:00:00 GMT", pre_leap).is_some(),
        "leap day 2024-02-29 must be accepted"
    );

    // Extreme max_cooldown_secs = u64::MAX with jitter_ratio = 0.5 must not panic.
    let extreme_cfg = CircuitBreakerConfig {
        base_cooldown_secs: u64::MAX,
        captcha_base_cooldown_secs: u64::MAX,
        max_cooldown_secs: u64::MAX,
        failure_threshold: 1,
        jitter_ratio: 0.5,
    };
    let cb = CircuitBreaker::with_clock(extreme_cfg, Arc::new(MockClock::new()));
    cb.record_failure(TripReason::RateLimited429, None);
    assert_eq!(
        cb.state_kind(),
        CircuitBreakerStateKind::Open,
        "extreme cooldown config must trip cleanly without panicking"
    );
}

// 3. Google2: 1-item [[["你好","en"]]] rejected when expected_len == 2; 5xx retries once; Timeout zero retries.
#[tokio::test]
async fn test_google2_misparsed_shape_5xx_retry_and_timeout_no_retry() {
    // 1-item nested shape [[["你好","en"]]] must NOT parse as 2 items ["你好", "en"].
    let srv_shape = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([[["你好", "en"]]])))
        .expect(1)
        .mount(&srv_shape)
        .await;
    let g2_shape = rstrans_engine::providers::google2::Google2Provider::new(
        "g2".to_owned(),
        &srv_shape.uri(),
        Some("key".to_owned()),
        None,
        5_000,
    )
    .expect("google2 provider");
    let err = g2_shape
        .translate_batch(
            &["one", "two"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("1-item [[[\"你好\",\"en\"]]] must be rejected when expecting 2 items");
    assert!(
        matches!(err, EngineError::InvalidResponse(_)),
        "expected InvalidResponse, got {err:?}"
    );

    // 503 retries exactly once and succeeds on second attempt.
    let srv_503 = MockServer::start().await;
    let hits_503 = Arc::new(AtomicUsize::new(0));
    let hits_503_bg = Arc::clone(&hits_503);
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(move |_: &wiremock::Request| {
            let n = hits_503_bg.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_json(json!([["重试成功"]]))
            }
        })
        .expect(2)
        .mount(&srv_503)
        .await;
    let g2_503 = rstrans_engine::providers::google2::Google2Provider::new(
        "g2".to_owned(),
        &srv_503.uri(),
        Some("key".to_owned()),
        None,
        5_000,
    )
    .expect("google2 503 provider");
    let ok = g2_503
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("503 should retry once and succeed");
    assert_eq!(
        ok,
        vec!["重试成功".to_owned()],
        "expected retried translation"
    );

    // Timeout must NOT retry (exact 1 HTTP request).
    let srv_timeout = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(800)))
        .expect(1)
        .mount(&srv_timeout)
        .await;
    let g2_to = rstrans_engine::providers::google2::Google2Provider::new(
        "g2".to_owned(),
        &srv_timeout.uri(),
        Some("key".to_owned()),
        None,
        500,
    )
    .expect("google2 timeout provider");
    let to_err = g2_to
        .translate_batch(
            &["slow"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("slow server should time out");
    assert!(
        matches!(to_err, EngineError::Timeout),
        "expected Timeout without retry, got {to_err:?}"
    );
}

// 4. OpenAI: <think> stripping, bare JSON array, non-wrapping fence, persistent Minimal mode, multimodal content.
#[tokio::test]
async fn test_openai_think_bare_array_multimodal_and_persistent_minimal_mode() {
    let srv = MockServer::start().await;
    let call_count = Arc::new(AtomicUsize::new(0));
    let saw_temp_flags = Arc::new(Mutex::new(Vec::<bool>::new()));
    let cc = Arc::clone(&call_count);
    let stf = Arc::clone(&saw_temp_flags);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let n = cc.fetch_add(1, Ordering::SeqCst);
            let body: serde_json::Value = req.body_json().expect("valid JSON request body");
            let has_temp = body.get("temperature").is_some();
            stf.lock().expect("flags mutex").push(has_temp);
            match n {
                0 => ResponseTemplate::new(400)
                    .set_body_string(r#"{"error":"unsupported parameter: temperature"}"#),
                1 => ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "content": "<THINK>reasoning step</think>\n[\"你好\", \"世界\"]"
                        }
                    }]
                })),
                _ => ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{
                        "message": {
                            "content": [
                                {"type": "text", "text": "Use ```rust\nlet x = 1;\n``` in code"}
                            ]
                        }
                    }]
                })),
            }
        })
        .expect(3)
        .mount(&srv)
        .await;

    let cfg = openai_cfg("oa", &format!("{}/v1", srv.uri()), Some("sk-test"));
    let provider =
        rstrans_engine::build_provider(&cfg, &RuntimeConfig::default().network).expect("provider");

    // First call: sends Standard (400), retries Minimal (200 with <think> + bare JSON array).
    let first = provider
        .translate_batch(
            &["hello", "world"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("first call should fallback to Minimal and parse bare array after <think>");
    assert_eq!(
        first,
        vec!["你好".to_owned(), "世界".to_owned()],
        "expected bare JSON array translations after <think> stripping"
    );

    // Second call: must go straight to Minimal (3 total requests across 2 calls) & preserve non-wrapping fence.
    let second = provider
        .translate_batch(
            &["Use rust code"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("second call should skip 400 and decode multimodal content");
    assert_eq!(
        second,
        vec!["Use ```rust\nlet x = 1;\n``` in code".to_owned()],
        "non-wrapping code fence in multimodal text content must be preserved"
    );

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        3,
        "persistent force_minimal must avoid a second 400 round-trip"
    );
    assert_eq!(
        *saw_temp_flags.lock().expect("flags mutex"),
        vec![true, false, false],
        "only the very first request should send temperature"
    );
}

// 5. Bing WebV3: extreme TTL, multi data-iid prefers translator.*, 4-elem abuse helper, CAPTCHA HTML,
//    max_items cap == 1, 401 refresh failure clears stale token.
#[tokio::test]
async fn test_bing_web_auth_edge_cases_captcha_and_stale_token_clearing() {
    let srv = MockServer::start().await;
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let ah = Arc::clone(&auth_hits);
    Mock::given(method("GET"))
        .and(path("/translator"))
        .respond_with(move |_: &wiremock::Request| {
            let n = ah.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let html = r#"
                    <script>IG : 'IGVAL123'</script>
                    <div data-iid="other.111"></div>
                    <div data-iid="translator.5099"></div>
                    <script>var params_AbusePreventionHelper = [123456,"tok-0",9999999999999999999,true];</script>
                "#;
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string(html)
            } else {
                // Simulate CAPTCHA HTML returned on /translator during refresh after 401.
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<html><body>Please solve captcha</body></html>")
            }
        })
        .expect(2)
        .mount(&srv)
        .await;

    Mock::given(method("POST"))
        .and(path("/ttranslatev3"))
        .respond_with(move |req: &wiremock::Request| {
            let url = req.url.to_string();
            assert!(
                url.contains("translator.5099"),
                "Bing WebV3 must prefer translator.* data-iid, got {url}"
            );
            ResponseTemplate::new(200).set_body_json(json!({ "statusCode": 205 }))
        })
        .expect(1)
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::bing::BingProvider::with_web_url(
        "bing".to_owned(),
        format!("{}/translator", srv.uri()),
        None,
        5_000,
    )
    .expect("bing web provider");
    assert_eq!(
        provider.max_items_cap(),
        Some(1),
        "Bing WebV3 must enforce max_items_cap == Some(1)"
    );

    let err = provider
        .translate_batch(
            &["hello"],
            "en",
            "zh_Hans",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("statusCode 205 followed by CAPTCHA refresh must return CaptchaDetected");
    assert!(
        matches!(err, EngineError::CaptchaDetected),
        "expected CaptchaDetected on /translator challenge page, got {err:?}"
    );
    assert_eq!(
        auth_hits.load(Ordering::SeqCst),
        2,
        "refresh must run once after 205/401 and clear stale token when refresh fails"
    );
}

// 6. Google legacy: oversized GET auto-routes straight to POST client=at; empty arrays rejected.
#[tokio::test]
async fn test_google_oversized_routes_to_at_and_empty_arrays_rejected() {
    let srv = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "at"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sentences": [{ "trans": "超长直走POST" }]
        })))
        .expect(1)
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google".to_owned(),
        &srv.uri(),
        None,
        None,
        5_000,
    )
    .expect("google provider");
    let huge = "中".repeat(250); // 250 * 9 = 2250 > 1800
    let ok = provider
        .translate_batch(
            &[huge.as_str()],
            "zh-CN",
            "en",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("oversized text must route straight to POST client=at");
    assert_eq!(
        ok,
        vec!["超长直走POST".to_owned()],
        "unexpected POST result"
    );

    // Empty response arrays must be rejected for non-empty input.
    let srv_empty = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .respond_with(ResponseTemplate::new(200).set_body_string("[[]]"))
        .expect(1)
        .mount(&srv_empty)
        .await;
    let empty_provider = rstrans_engine::providers::google::GoogleProvider::new(
        "google".to_owned(),
        &srv_empty.uri(),
        None,
        5_000,
    )
    .expect("google empty provider");
    let err = empty_provider
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("[[]] response must be rejected for non-empty input");
    assert!(
        matches!(err, EngineError::InvalidResponse(_)),
        "expected InvalidResponse for [[]], got {err:?}"
    );
}

// 7. Protect edge cases: CJK after URL, IPv6 URL, ___rst0__, lowercase __rst0__ literal,
//    4-backtick & tilde fences, {:?}/{:#?}/%ld/%zu/%c/%T, unquoted/multi-class notranslate.
#[test]
fn test_protect_extended_edge_cases() {
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: false,
        ..GlossaryConfig::default()
    });

    // CJK right after URL + IPv6 URL.
    let url_input = "参见https://example.com/docs，这里说明 http://[::1]:8080/api。";
    let p_url = protect(url_input, ProtectionStyle::OpaqueToken, &glossary);
    assert_eq!(p_url.placeholders.len(), 2, "expected 2 URL placeholders");
    assert_eq!(
        p_url.placeholders[0].original, "https://example.com/docs",
        "URL must stop before CJK comma"
    );
    assert_eq!(
        p_url.placeholders[1].original, "http://[::1]:8080/api",
        "IPv6 URL must stay intact"
    );

    // Lowercase __rst0__ literal alongside another placeholder must not collide.
    let lit_input = "literal __rst0__ and `code`";
    let p_lit = protect(lit_input, ProtectionStyle::OpaqueToken, &glossary);
    assert!(
        !p_lit.placeholders[0].token.starts_with("__RST0"),
        "token prefix must avoid case-insensitive collision with __rst0__, got {:?}",
        p_lit.placeholders[0].token
    );
    let r_lit = restore(&p_lit, &p_lit.masked);
    assert_eq!(r_lit.text, lit_input, "round-trip with __rst0__ literal");

    // Overlapping triple-underscore "___rst0__" tolerant restore.
    let simple = protect("run `fn`", ProtectionStyle::OpaqueToken, &glossary);
    let r_overlap = restore(&simple, "run ___rst0__");
    assert_eq!(
        r_overlap.text, "run _`fn`",
        "overlapping ___rst0__ must restore inner __rst0__"
    );
    assert!(
        r_overlap.missing_tokens.is_empty(),
        "no tokens missing after tolerant overlap restore"
    );

    // 4-backtick and tilde fences.
    let fences = "Header\n````md\n```rust\nlet x = 1;\n```\n````\nMid\n~~~\nlet y = 2;\n~~~\nTail";
    let p_fence = protect(fences, ProtectionStyle::OpaqueToken, &glossary);
    assert_eq!(
        p_fence.placeholders.len(),
        2,
        "4-backtick nested fence and tilde fence must each be masked as 1 block"
    );
    assert_eq!(
        restore(&p_fence, &p_fence.masked).text,
        fences,
        "fenced blocks round-trip verbatim"
    );

    // Extended Rust/Python brace specs & C/Go printf specifiers.
    let fmt = "vals {:?} {:#?} {:>10} {x!r} %ld %zu %c %T";
    let p_fmt = protect(fmt, ProtectionStyle::OpaqueToken, &glossary);
    assert_eq!(
        p_fmt.placeholders.len(),
        8,
        "all 8 extended format placeholders must match: {:?}",
        p_fmt.placeholders
    );

    // Unquoted / multi-class notranslate & translate=no spans.
    let html_in = protect(
        "see `foo` and `bar` and `baz`",
        ProtectionStyle::HtmlSpan,
        &glossary,
    );
    let translated_html = r#"见 <span class=notranslate>`foo`</span> 和 <span class="hl notranslate extra">`bar`</span> 和 <span translate="no">`baz`</span>"#;
    let r_html = restore(&html_in, translated_html);
    assert!(
        r_html.missing_tokens.is_empty(),
        "unquoted/multi-class/translate=no spans must restore cleanly: {:?}",
        r_html.missing_tokens
    );
}

// 8. Lang: Chinese comment with fenced Rust block and double-backtick inline code.
#[test]
fn test_lang_skips_fenced_code_and_double_backtick_inline_code() {
    let zh_with_fence = "示例：\n```rust\nlet very_long_identifier_name = compute_something();\nlet another_identifier = do_more_work();\n```\n完成。";
    assert!(
        is_target_language(zh_with_fence, "zh-CN"),
        "Chinese comment with fenced Rust block must still detect as zh-CN"
    );
    assert_eq!(
        detect_language(zh_with_fence),
        "zh",
        "Chinese comment with fenced Rust block must detect as zh"
    );

    let zh_double_bt = "调用 `` `HashMap<String, Vec<usize>>::with_capacity` `` 初始化映射";
    assert!(
        is_target_language(zh_double_bt, "zh-CN"),
        "double-backtick inline code containing nested backtick must be stripped"
    );
}

// 9. Pipeline: translate_for_var_name & test_providers avoid en->en; dedup cache lookup count;
//    multi-chunk failover preserves completed chunk.
#[derive(Debug, Default)]
struct CountingStore {
    get_key_count: AtomicUsize,
}
impl TranslationStore for CountingStore {
    fn get_batch<'a>(
        &'a self,
        keys: &'a [rstrans_engine::StoreKeyRef<'a>],
    ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
        self.get_key_count.fetch_add(keys.len(), Ordering::SeqCst);
        let len = keys.len();
        Box::pin(async move { Ok(vec![None; len]) })
    }
    fn put_batch(&self, _entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn test_pipeline_en_source_guard_dedup_cache_and_multichunk_failover() {
    let srv_a = MockServer::start().await;
    let srv_b = MockServer::start().await;
    let a_calls = Arc::new(AtomicUsize::new(0));
    let a_calls_bg = Arc::clone(&a_calls);

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = a_calls_bg.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{"message": {"content": "{\"translations\":[\"first done\"]}"}}]
                }))
            } else {
                ResponseTemplate::new(429)
            }
        })
        .mount(&srv_a)
        .await;

    let b_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let b_seen_bg = Arc::clone(&b_seen);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("json");
            let user = body["messages"][1]["content"].as_str().unwrap_or("");
            b_seen_bg.lock().expect("b_seen").push(user.to_owned());
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"translations\":[\"second done\"]}"}}]
            }))
        })
        .mount(&srv_b)
        .await;

    let store = Arc::new(CountingStore::default());
    let mut cfg_a = openai_cfg("a", &format!("{}/v1", srv_a.uri()), Some("k"));
    cfg_a.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 1,
        max_chars: 1000,
    });
    let mut cfg_b = openai_cfg("b", &format!("{}/v1", srv_b.uri()), Some("k"));
    cfg_b.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 1,
        max_chars: 1000,
    });

    let engine = TranslationEngine::with_clock(
        base_config(vec![cfg_a, cfg_b]),
        Arc::<CountingStore>::clone(&store),
        Arc::new(MockClock::new()),
    )
    .expect("engine");

    // Duplicate items should only look up 2 unique keys per runnable provider (4 total for 2 providers).
    let res = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec![
                    "alpha".to_owned(),
                    "alpha".to_owned(),
                    "beta".to_owned(),
                    "alpha".to_owned(),
                ],
                source_lang: Some("auto".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("multi-chunk failover should succeed");

    assert_eq!(
        store.get_key_count.load(Ordering::SeqCst),
        4,
        "2 unique texts across 2 providers must issue 4 cache key lookups, not 8"
    );
    assert_eq!(
        res.items[0].text, "first done",
        "chunk 0 preserved from provider a"
    );
    assert_eq!(
        res.items[1].text, "first done",
        "duplicate alpha receives chunk 0 result"
    );
    assert_eq!(
        res.items[2].text, "second done",
        "chunk 1 failed over to provider b"
    );
    assert_eq!(
        res.items[3].text, "first done",
        "duplicate alpha receives chunk 0 result"
    );

    // Provider b must ONLY have been asked to translate "beta", NOT "alpha".
    let seen = b_seen.lock().expect("b_seen");
    assert_eq!(
        seen.len(),
        1,
        "provider b should receive exactly 1 remaining chunk"
    );
    assert!(
        seen[0].contains("beta") && !seen[0].contains("alpha"),
        "provider b must not re-translate completed chunk 'alpha': {seen:?}"
    );
}

// 10. Localhost bypasses global network.proxy, and pipeline handles en->en & all-cooling with InitFailed.
#[tokio::test]
async fn test_localhost_bypasses_global_proxy_and_en_probe_and_partial_status() {
    let local_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("json body");
            let sys = body["messages"][0]["content"].as_str().unwrap_or("");
            assert!(
                !sys.contains("from en to en"),
                "must never ask provider to translate from en to en: {sys}"
            );
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"translations\":[\"local ok\"]}"}}]
            }))
        })
        .mount(&local_srv)
        .await;

    let mut cfg = base_config(vec![
        openai_cfg("local", &format!("{}/v1", local_srv.uri()), None),
        // Second provider fails to initialize (missing key for non-localhost).
        openai_cfg("broken", "https://api.deepseek.com/v1", None),
    ]);
    // Configure a dead proxy; localhost MUST bypass it!
    cfg.network.proxy = Some("http://127.0.0.1:1".to_owned());
    cfg.languages.source = "en".to_owned();
    cfg.languages.target = "en".to_owned();
    cfg.languages.secondary = "zh-CN".to_owned();

    let engine =
        TranslationEngine::with_clock(cfg, Arc::new(NoopStore), Arc::new(MockClock::new()))
            .expect("engine");

    let res = translate_single(
        &engine,
        "连接池",
        Some("auto"),
        Some("en"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("localhost provider must bypass dead proxy");
    assert_eq!(
        res.text, "local ok",
        "expected translation from local provider"
    );
}

#[tokio::test]
async fn test_init_failed_not_masked_and_partial_returns_rate_limited() {
    let srv_429 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "45"))
        .mount(&srv_429)
        .await;
    let cooling_cfg = base_config(vec![
        openai_cfg("rate_limited", &format!("{}/v1", srv_429.uri()), Some("k")),
        openai_cfg("broken", "https://api.deepseek.com/v1", None),
    ]);
    let cooling_engine =
        TranslationEngine::with_clock(cooling_cfg, Arc::new(NoopStore), Arc::new(MockClock::new()))
            .expect("cooling engine");
    // Config error on fallback provider still surfaces as Err(Config(_)) without masking.
    let err = cooling_engine
        .translate_batch_partial(
            BatchTranslateRequest {
                items: vec!["need translation".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("InitFailed fallback Config error must not be masked");
    assert!(
        matches!(err, EngineError::Config(_)),
        "expected Config error when InitFailed fallback exists, got {err:?}"
    );

    // Pure runnable all-cooling engine returns PartialBatchOutcome::RateLimited.
    let pure_cooling = TranslationEngine::with_clock(
        base_config(vec![openai_cfg(
            "rate_limited",
            &format!("{}/v1", srv_429.uri()),
            Some("k"),
        )]),
        Arc::new(NoopStore),
        Arc::new(MockClock::new()),
    )
    .expect("pure cooling engine");
    let partial = pure_cooling
        .translate_batch_partial(
            BatchTranslateRequest {
                items: vec!["need translation".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("partial outcome");
    assert!(
        matches!(
            partial,
            rstrans_engine::PartialBatchOutcome::RateLimited {
                next_retry_after_secs: 45,
                ..
            }
        ),
        "all-cooling runnable engine should return PartialBatchOutcome::RateLimited(45), got {partial:?}"
    );
}

#[tokio::test]
async fn test_openai_single_item_fallback_preserves_succeeded_items_on_mid_chunk_failover() {
    let p1 = MockServer::start().await;
    let p2 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            let body = String::from_utf8_lossy(&req.body);
            if body.contains("Alpha item") && body.contains("Beta item") {
                // Force single-item fallback via length-mismatched JSON envelope.
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{ "message": { "content": "{\"translations\":[\"wrong-len\"]}" } }]
                }))
            } else if body.contains("Alpha item") {
                ResponseTemplate::new(200).set_body_json(json!({
                    "choices": [{ "message": { "content": "甲项" } }]
                }))
            } else {
                ResponseTemplate::new(429).set_body_string("Too Many Requests")
            }
        })
        .mount(&p1)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": "乙项" } }]
        })))
        .mount(&p2)
        .await;

    let cfg = base_config(vec![
        openai_cfg("p1", &format!("{}/v1", p1.uri()), Some("k1")),
        openai_cfg("p2", &format!("{}/v1", p2.uri()), Some("k2")),
    ]);
    let engine =
        TranslationEngine::with_clock(cfg, Arc::new(NoopStore), Arc::new(MockClock::new()))
            .expect("engine");

    let batch = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["Alpha item".to_owned(), "Beta item".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("failover must succeed");

    let texts: Vec<&str> = batch.items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts, vec!["甲项", "乙项"]);
    assert_eq!(
        batch.items[0].provider_id, "p1",
        "first item succeeded on p1 and must keep p1 attribution"
    );
    assert_eq!(
        batch.items[1].provider_id, "p2",
        "second item failed over to p2 and must carry p2 attribution"
    );

    let p2_reqs = p2.received_requests().await.expect("p2 requests");
    assert_eq!(p2_reqs.len(), 1, "p2 should only receive failed item");
    let p2_body = String::from_utf8_lossy(&p2_reqs[0].body);
    assert!(
        p2_body.contains("Beta item") && !p2_body.contains("Alpha item"),
        "p2 must only translate Beta item, got: {p2_body}"
    );
}

#[tokio::test]
async fn test_bing_web_auth_page_with_show_captcha_js_still_parses_tokens() {
    let srv = MockServer::start().await;
    let html = r#"<!doctype html><html><head><script>
        var cfg = { ShowCaptcha: false, IG:"ABC123DEF456" };
        var params_AbusePreventionHelper = [1700000000000, "tok_ok", 3600000];
    </script></head><body data-iid="translator.5028"></body></html>"#;
    Mock::given(method("GET"))
        .and(path("/translator"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/html; charset=utf-8")
                .set_body_string(html),
        )
        .expect(1)
        .mount(&srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/ttranslatev3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "translations": [{ "text": "正常译文", "to": "zh-Hans" }] }
        ])))
        .expect(1)
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::bing::BingProvider::with_web_url(
        "bing".to_owned(),
        format!("{}/translator", srv.uri()),
        None,
        5_000,
    )
    .expect("bing web provider");
    let out = provider
        .translate_batch(
            &["Hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("ShowCaptcha JS flag in valid Bing HTML must not trip CAPTCHA");
    assert_eq!(out, vec!["正常译文".to_owned()]);
}

#[test]
fn test_rate_limiter_clamps_excessive_max_concurrency_without_panic() {
    let rl = rstrans_engine::RateLimiter::new(&RateLimitConfig {
        max_concurrency: usize::MAX,
        requests_per_sec: 10.0,
        burst: 2,
    });
    assert!(rl.matches_concurrency(&RateLimitConfig {
        max_concurrency: tokio::sync::Semaphore::MAX_PERMITS,
        requests_per_sec: 10.0,
        burst: 2,
    }));
}

#[test]
fn test_glossary_matches_cjk_adjacent_ascii_and_omits_overridden_dnt_from_prompt() {
    let mut terms = BTreeMap::new();
    terms.insert("API".to_owned(), "接口".to_owned());
    let g = Glossary::from_config(&GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: true,
        do_not_translate: vec!["API".to_owned(), "api".to_owned()],
        terms,
    });
    let prompt = g
        .format_prompt_fragment(&["调用API接口并使用Rust编译"])
        .expect("prompt fragment");
    assert!(
        prompt.contains("\"API\" -> \"接口\""),
        "CJK-adjacent API must match glossary term: {prompt}"
    );
    assert!(
        prompt.contains("Rust"),
        "CJK-adjacent Rust must match builtin DNT: {prompt}"
    );
    assert!(
        !prompt.contains("do not translate): API"),
        "overridden DNT term API must not appear in DNT prompt list: {prompt}"
    );
}

#[tokio::test]
async fn test_openai_rejects_truncated_json_fence_and_translations_prose_envelope() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = calls_c.fetch_add(1, Ordering::SeqCst);
            let content = if n == 0 {
                "```json\n{\"translations\":[\"被截断的"
            } else {
                "Here is the result: {\"translations\":[]}"
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": content } }]
            }))
        })
        .mount(&srv)
        .await;

    let provider = rstrans_engine::providers::openai::OpenAiProvider::from_config(
        &openai_cfg("oa", &format!("{}/v1", srv.uri()), Some("sk-test")),
        None,
        5_000,
    )
    .expect("openai provider");

    let err1 = provider
        .translate_batch(
            &["Hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("truncated json fence must fail");
    assert!(
        matches!(err1, EngineError::InvalidResponse(_)),
        "expected InvalidResponse for truncated json fence, got {err1:?}"
    );

    let err2 = provider
        .translate_batch(
            &["Hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("prose-wrapped translations envelope must fail");
    assert!(
        matches!(err2, EngineError::InvalidResponse(_)),
        "expected InvalidResponse for prose-wrapped envelope, got {err2:?}"
    );
}

#[test]
fn test_protect_avoids_collision_with_spaced_token_stem_in_source() {
    let glossary = Glossary::from_config(&GlossaryConfig::default());
    let src = "Use __ RST0 __ literally with `foo()`";
    let p = rstrans_engine::protect(src, rstrans_engine::ProtectionStyle::OpaqueToken, &glossary);
    let r = rstrans_engine::restore(&p, &p.masked);
    assert_eq!(
        r.text, src,
        "spaced literal __ RST0 __ must not collide with generated placeholders"
    );
}

#[tokio::test]
async fn test_translate_batch_partial_preserves_in_call_chunks_before_429() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = calls_bg.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_json(json!([["第一条"]]))
            } else {
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "5")
                    .set_body_string("rate limited")
            }
        })
        .mount(&srv)
        .await;

    let mut prov = google2_cfg("g2", &srv.uri());
    prov.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 1,
        max_chars: 1000,
    });
    let engine = TranslationEngine::new(
        base_config(vec![prov]),
        Arc::new(InMemoryTestStore::default()),
    )
    .expect("engine");
    let outcome = engine
        .translate_batch_partial(
            BatchTranslateRequest {
                items: vec!["First item".to_owned(), "Second item".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("partial batch must succeed on 429");
    match outcome {
        rstrans_engine::PartialBatchOutcome::RateLimited { items, .. } => {
            assert_eq!(items.len(), 2);
            assert_eq!(
                items[0].as_ref().map(|i| i.text.as_str()),
                Some("第一条"),
                "chunk translated before later 429 must be preserved in first-call partial outcome"
            );
            assert!(items[1].is_none(), "rate-limited chunk stays None");
        }
        other @ rstrans_engine::PartialBatchOutcome::Complete(_) => {
            panic!("expected RateLimited partial outcome, got {other:?}")
        }
    }
}

#[test]
fn test_wave3_lang_protect_circuit_and_bing_regressions() {
    assert_eq!(
        rstrans_engine::detect_language("Привет мир あ"),
        "ru",
        "single kana must not override dominant Cyrillic text"
    );
    assert!(
        rstrans_engine::is_target_language(
            "说明\r```rust\rlet very_long_ascii = 1;\r```\r完成",
            "zh-CN"
        ),
        "CR-only fenced code blocks must be stripped before script detection"
    );

    let glossary = Glossary::from_config(&GlossaryConfig::default());
    let quoted_url = rstrans_engine::protect(
        "See 'https://example.com/docs' for details",
        rstrans_engine::ProtectionStyle::OpaqueToken,
        &glossary,
    );
    assert_eq!(
        quoted_url.placeholders[0].original, "https://example.com/docs",
        "unmatched closing single quote must not be swallowed into URL placeholder"
    );
    let indented_fence = rstrans_engine::protect(
        "Intro\n```md\n    ```\ninner\n```\nOutro",
        rstrans_engine::ProtectionStyle::OpaqueToken,
        &glossary,
    );
    assert_eq!(
        indented_fence.placeholders[0].original, "```md\n    ```\ninner\n```",
        "4-space indented fence inside block must not prematurely close outer fence"
    );

    let clock = Arc::new(MockClock::new());
    let clock_for_cb = Arc::clone(&clock);
    let cb = CircuitBreaker::with_clock(
        CircuitBreakerConfig {
            failure_threshold: 1,
            base_cooldown_secs: 10,
            captcha_base_cooldown_secs: 10,
            max_cooldown_secs: 60,
            jitter_ratio: 0.0,
        },
        clock_for_cb,
    );
    cb.record_failure(
        TripReason::ConsecutiveFailures,
        Some(Duration::from_secs(1)),
    );
    assert_eq!(cb.retry_after_secs(), Some(10), "open breaker reports wait");
    clock.advance(Duration::from_secs(11));
    let probe = cb.acquire().expect("half-open probe");
    assert_eq!(
        cb.retry_after_secs(),
        Some(1),
        "in-flight HalfOpen probe reports 1s wait"
    );
    drop(probe);
    assert_eq!(
        cb.retry_after_secs(),
        None,
        "dropped HalfOpen probe releases wait"
    );
}

#[tokio::test]
async fn test_google_rejects_whitespace_only_and_skips_clients5_on_oversized() {
    let gtx = MockServer::start().await;
    let c5 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([[["   ", "hello"]]])))
        .expect(1)
        .mount(&gtx)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "at"))
        .respond_with(ResponseTemplate::new(414).set_body_string("uri too long"))
        .expect(1)
        .mount(&gtx)
        .await;
    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(["不应调用"])))
        .expect(0)
        .mount(&c5)
        .await;

    let provider = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google".to_owned(),
        &gtx.uri(),
        Some(&c5.uri()),
        None,
        5_000,
    )
    .expect("google provider");

    let ws_err = provider
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("whitespace-only translation must be rejected");
    assert!(
        matches!(ws_err, EngineError::InvalidResponse(_)),
        "expected InvalidResponse, got {ws_err:?}"
    );

    let big = "word ".repeat(500);
    let big_err = provider
        .translate_batch(
            &[big.as_str()],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("oversized POST 414 must fail without falling back to clients5");
    assert!(
        matches!(big_err, EngineError::HttpStatus { status: 414, .. }),
        "expected HttpStatus 414 from POST client=at, got {big_err:?}"
    );
}

#[tokio::test]
async fn test_google_skips_clients5_after_gtx_414_and_oversized_without_at_fallback() {
    let gtx = MockServer::start().await;
    let c5 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .respond_with(ResponseTemplate::new(414).set_body_string("uri too long"))
        .expect(1)
        .mount(&gtx)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "at"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .expect(1)
        .mount(&gtx)
        .await;
    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(["不应调用"])))
        .expect(0)
        .mount(&c5)
        .await;

    let provider_at = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google-at".to_owned(),
        &gtx.uri(),
        Some(&c5.uri()),
        None,
        5_000,
    )
    .expect("google provider with at");
    let err_414_then_500 = provider_at
        .translate_batch(
            &["short payload"],
            "AUTO",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("gtx 414 -> at 500 must fail without calling clients5");
    assert!(
        matches!(
            err_414_then_500,
            EngineError::HttpStatus { status: 500, .. }
        ),
        "expected merged 500 error without clients5 call, got {err_414_then_500:?}"
    );

    // Oversized input with AtFallback::Disabled must still skip GET clients5 after gtx 429.
    let gtx_no_at = MockServer::start().await;
    let c5_no_at = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .and(query_param("sl", "auto"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&gtx_no_at)
        .await;
    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(["不应调用"])))
        .expect(0)
        .mount(&c5_no_at)
        .await;

    let provider_no_at = rstrans_engine::providers::google::GoogleProvider::with_fallback(
        "google-no-at".to_owned(),
        &gtx_no_at.uri(),
        Some(&c5_no_at.uri()),
        None,
        5_000,
    )
    .expect("google provider without at");
    let big = "word ".repeat(500);
    let err_oversized_429 = provider_no_at
        .translate_batch(
            &[big.as_str()],
            "AUTO",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect_err("oversized gtx 429 with AtFallback::Disabled must skip clients5");
    assert!(
        matches!(err_oversized_429, EngineError::RateLimited429 { .. }),
        "expected RateLimited429 without clients5 call, got {err_oversized_429:?}"
    );
}

#[tokio::test]
async fn test_openai_reasoning_model_sends_minimal_first_request_and_rejects_blank_translation() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("json body");
            assert!(
                body.get("temperature").is_none(),
                "reasoning model must omit temperature on first request: {body}"
            );
            assert!(
                body.get("response_format").is_none(),
                "reasoning model must omit response_format on first request: {body}"
            );
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": r#"{"translations":["最小请求成功"]}"# } }]
            }))
        })
        .expect(1)
        .mount(&srv)
        .await;

    let cfg = ProviderConfig {
        id: "openai-r".to_owned(),
        r#type: ProviderType::OpenaiCompatible,
        enabled: true,
        mirror: None,
        base_url: Some(format!("{}/v1", srv.uri())),
        model: Some("o3-mini".to_owned()),
        api_key_env: None,
        api_key: Some("test-key".to_owned()),
        rate_limit: Some(fast_rl()),
        batch: None,
        timeout_ms: Some(5_000),
    };
    let engine = TranslationEngine::new(base_config(vec![cfg]), Arc::new(NoopStore)).unwrap();
    let ok = translate_single(
        &engine,
        "Hello reasoning model",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("o3-mini minimal request succeeds");
    assert_eq!(ok.text, "最小请求成功");

    srv.reset().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "content": r#"{"translations":["   "]}"# } }]
        })))
        .mount(&srv)
        .await;

    let err = translate_single(
        &engine,
        "Non-empty input",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("whitespace-only translation must fail");
    assert!(
        matches!(err, EngineError::InvalidResponse(_)),
        "expected InvalidResponse, got {err:?}"
    );
}

#[tokio::test]
async fn test_bing_concurrent_401_coalesces_refresh_and_google2_rejects_blank_translation() {
    let bing_srv = MockServer::start().await;
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits_bg = Arc::clone(&auth_hits);
    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(move |_: &wiremock::Request| {
            let n = auth_hits_bg.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_string(if n == 0 { "jwt-0" } else { "jwt-1" })
        })
        .mount(&bing_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .and(header("authorization", "Bearer jwt-0"))
        .respond_with(|req: &wiremock::Request| {
            if String::from_utf8_lossy(&req.body).contains("warmup") {
                ResponseTemplate::new(200)
                    .set_body_json(json!([{ "translations": [{ "text": "预热" }] }]))
            } else {
                ResponseTemplate::new(401).set_delay(Duration::from_millis(30))
            }
        })
        .mount(&bing_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .and(header("authorization", "Bearer jwt-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "translations": [{ "text": "并发刷新成功" }] }])),
        )
        .mount(&bing_srv)
        .await;

    let bing = rstrans_engine::providers::bing::BingProvider::with_urls(
        "bing".to_owned(),
        format!("{}/translate/auth", bing_srv.uri()),
        format!("{}/translate", bing_srv.uri()),
        None,
        5_000,
    )
    .expect("bing provider");
    let mode = rstrans_engine::TranslateMode::Standard;
    let warmed = bing
        .translate_batch(
            &["warmup"],
            "en",
            "zh-CN",
            None,
            mode,
            CancellationToken::new(),
        )
        .await
        .expect("warmup");
    assert_eq!(warmed, vec!["预热"]);
    assert_eq!(auth_hits.load(Ordering::SeqCst), 1);

    let (r1, r2) = tokio::join!(
        bing.translate_batch(
            &["req-a"],
            "en",
            "zh-CN",
            None,
            mode,
            CancellationToken::new()
        ),
        bing.translate_batch(
            &["req-b"],
            "en",
            "zh-CN",
            None,
            mode,
            CancellationToken::new()
        ),
    );
    assert_eq!(r1.expect("r1"), vec!["并发刷新成功"]);
    assert_eq!(r2.expect("r2"), vec!["并发刷新成功"]);
    assert_eq!(
        auth_hits.load(Ordering::SeqCst),
        2,
        "401 refresh must coalesce"
    );

    assert_google2_empty_and_blank_rejection().await;
}

async fn assert_google2_empty_and_blank_rejection() {
    let g2_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("json");
            assert_eq!(
                body,
                json!([[["hello"], "auto", "zh-CN"], "wt_lib"]),
                "empty source_lang must normalize to auto"
            );
            ResponseTemplate::new(200).set_body_json(json!([["   "]]))
        })
        .expect(1)
        .mount(&g2_srv)
        .await;

    let g2 = rstrans_engine::providers::google2::Google2Provider::new(
        "g2".to_owned(),
        &g2_srv.uri(),
        Some("test-google2-key".to_owned()),
        None,
        5_000,
    )
    .expect("google2 provider");
    let mode = rstrans_engine::TranslateMode::Standard;
    assert_eq!(
        g2.translate_batch(&[], "", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect("empty batch"),
        Vec::<String>::new(),
        "empty google2 batch must return empty Vec without hitting upstream"
    );
    let blank_err = g2
        .translate_batch(
            &["hello"],
            "",
            "zh-CN",
            None,
            mode,
            CancellationToken::new(),
        )
        .await
        .expect_err("whitespace-only google2 translation must fail");
    assert!(
        matches!(blank_err, EngineError::InvalidResponse(_)),
        "expected InvalidResponse, got {blank_err:?}"
    );
}

#[tokio::test]
async fn test_openai_rejects_nested_error_hints_and_prefers_envelope_over_prose_array() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            let n = calls_bg.fetch_add(1, Ordering::SeqCst);
            let content = if n == 0 {
                r#"{"error":"overloaded","hints":["retry later"]}"#
            } else {
                "Translated [\"Hello\"] ->\n{\"translations\":[\"你好\"]}"
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{ "message": { "content": content } }]
            }))
        })
        .expect(2)
        .mount(&srv)
        .await;

    let engine = TranslationEngine::new(
        base_config(vec![openai_cfg(
            "openai",
            &format!("{}/v1", srv.uri()),
            Some("sk-test"),
        )]),
        Arc::new(NoopStore),
    )
    .expect("engine");

    let err = translate_single(
        &engine,
        "Hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("error object with nested hints array must be rejected");
    assert!(
        matches!(err, EngineError::InvalidResponse(_)),
        "expected InvalidResponse for error object with nested array, got {err:?}"
    );

    let ok = translate_single(
        &engine,
        "Hello",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("prose preamble quoting input array must still select TranslationsEnvelope");
    assert_eq!(
        ok.text, "你好",
        "expected envelope translation, not echoed source"
    );
}

#[tokio::test]
async fn test_empty_and_noise_only_batches_fast_path_and_no_providers_configured() {
    let engine = TranslationEngine::new(base_config(Vec::new()), Arc::new(NoopStore))
        .expect("engine with no providers");

    // Empty batch fast path.
    let empty = engine
        .translate_batch(
            BatchTranslateRequest {
                items: Vec::new(),
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Enabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("empty batch succeeds without providers");
    assert_eq!(empty.items, Vec::<BatchTranslateItem>::new());
    assert_eq!(
        (
            empty.cache_hits,
            empty.network_translated,
            empty.skipped_count
        ),
        (0, 0, 0)
    );

    // Whitespace & symbol-only noise batch fast-paths without requiring providers.
    let noise_inputs = vec![
        String::new(),
        "   \t\n ".to_owned(),
        "123456".to_owned(),
        "---===---".to_owned(),
    ];
    let noise = engine
        .translate_batch(
            BatchTranslateRequest {
                items: noise_inputs.clone(),
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Enabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("noise-only batch skips locally without providers");
    assert_eq!(noise.skipped_count, 4);
    assert_eq!(noise.network_translated, 0);
    assert!(
        noise
            .items
            .iter()
            .all(|i| i.skipped && i.provider_id == "skip")
    );

    // Translatable item with no enabled providers returns NoProvidersConfigured.
    let mut disabled = google2_cfg("g2-off", "http://127.0.0.1:9");
    disabled.enabled = false;
    engine
        .update_config(base_config(vec![disabled]))
        .expect("update to disabled provider");
    let err = translate_single(
        &engine,
        "Hello world",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("all disabled providers must fail");
    assert!(matches!(err, EngineError::NoProvidersConfigured));

    // Pre-cancelled token returns Cancelled immediately.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let c_err = translate_single(
        &engine,
        "Hello world",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Enabled,
        pre_cancel,
    )
    .await
    .expect_err("pre-cancelled token must fail");
    assert!(matches!(c_err, EngineError::Cancelled));
}

#[tokio::test]
async fn test_mixed_skip_target_lang_enabled_vs_disabled_and_batch_dedup() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("json");
            let items = body[0][0].as_array().expect("items array");
            let translated: Vec<String> = items
                .iter()
                .map(|v| format!("译:{}", v.as_str().unwrap_or_default()))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!([translated]))
        })
        .expect(2)
        .mount(&srv)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let g2 = google2_cfg("g2", &srv.uri());
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: false,
        ..GlossaryConfig::default()
    });
    store.insert(
        &StoreKey {
            provider_id: "g2".to_owned(),
            provider_fingerprint: rstrans_engine::providers::provider_config_fingerprint(
                &g2,
                &RuntimeConfig::default().network,
            ),
            text: "cached text".to_owned(),
            source_lang: "en".to_owned(),
            target_lang: "zh-CN".to_owned(),
            glossary_hash: glossary.hash().to_owned(),
            mode: rstrans_engine::TranslateMode::Standard,
        },
        "命中缓存",
    );

    let engine = TranslationEngine::new(
        base_config(vec![g2]),
        Arc::<InMemoryTestStore>::clone(&store),
    )
    .expect("engine");

    let batch_enabled = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec![
                    "   ".to_owned(),
                    "已经是中文注释".to_owned(),
                    "cached text".to_owned(),
                    "dup item".to_owned(),
                    "dup item".to_owned(),
                ],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Enabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("mixed batch with skip enabled");
    assert_eq!(batch_enabled.skipped_count, 2);
    assert_eq!(batch_enabled.cache_hits, 1);
    assert_eq!(batch_enabled.network_translated, 2);
    assert_eq!(batch_enabled.items[1].text, "已经是中文注释");
    assert!(batch_enabled.items[1].skipped);
    assert_eq!(batch_enabled.items[2].text, "命中缓存");
    assert!(batch_enabled.items[2].from_cache);
    assert_eq!(batch_enabled.items[3].text, "译:dup item");
    assert_eq!(batch_enabled.items[4].text, "译:dup item");

    // With SkipTargetLang::Disabled, Chinese item is NOT skipped and hits upstream.
    let batch_disabled = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["已经是中文注释".to_owned()],
                source_lang: Some("auto".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("skip disabled translates target-lang item");
    assert_eq!(batch_disabled.skipped_count, 0);
    assert_eq!(batch_disabled.network_translated, 1);
    assert_eq!(batch_disabled.items[0].text, "译:已经是中文注释");
}

#[tokio::test]
async fn test_translate_batch_partial_combines_skipped_cached_in_call_and_429() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(move |_: &wiremock::Request| {
            if calls_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_json(json!([["块一结果"]]))
            } else {
                ResponseTemplate::new(429).insert_header("Retry-After", "17")
            }
        })
        .expect(2)
        .mount(&srv)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let mut g2 = google2_cfg("g2", &srv.uri());
    g2.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 1,
        max_chars: 1000,
    });
    let glossary = Glossary::from_config(&GlossaryConfig {
        enabled: false,
        ..GlossaryConfig::default()
    });
    store.insert(
        &StoreKey {
            provider_id: "g2".to_owned(),
            provider_fingerprint: rstrans_engine::providers::provider_config_fingerprint(
                &g2,
                &RuntimeConfig::default().network,
            ),
            text: "from cache".to_owned(),
            source_lang: "en".to_owned(),
            target_lang: "zh-CN".to_owned(),
            glossary_hash: glossary.hash().to_owned(),
            mode: rstrans_engine::TranslateMode::Standard,
        },
        "缓存值",
    );

    let engine = TranslationEngine::with_clock(
        base_config(vec![g2]),
        Arc::<InMemoryTestStore>::clone(&store),
        Arc::new(MockClock::new()),
    )
    .expect("engine");

    let outcome = engine
        .translate_batch_partial(
            BatchTranslateRequest {
                items: vec![
                    "中文跳过".to_owned(),
                    "   ".to_owned(),
                    "from cache".to_owned(),
                    "chunk one".to_owned(),
                    "chunk two".to_owned(),
                    "chunk one".to_owned(),
                ],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Enabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("partial batch returns RateLimited outcome");

    let rstrans_engine::PartialBatchOutcome::RateLimited {
        next_retry_after_secs,
        items,
        cache_hits,
        skipped_count,
    } = outcome
    else {
        panic!("expected PartialBatchOutcome::RateLimited");
    };
    assert_eq!(
        next_retry_after_secs, 30,
        "base cooldown 30s > Retry-After 17s"
    );
    assert_eq!(skipped_count, 2);
    assert_eq!(cache_hits, 1);
    assert_eq!(items.len(), 6);
    assert_eq!(items[0].as_ref().map(|i| i.text.as_str()), Some("中文跳过"));
    assert_eq!(items[1].as_ref().map(|i| i.text.as_str()), Some("   "));
    assert_eq!(items[2].as_ref().map(|i| i.text.as_str()), Some("缓存值"));
    assert_eq!(items[3].as_ref().map(|i| i.text.as_str()), Some("块一结果"));
    assert!(items[4].is_none(), "chunk two hit 429 and must be None");
    assert_eq!(
        items[5].as_ref().map(|i| i.text.as_str()),
        Some("块一结果"),
        "duplicate of chunk one must also be populated"
    );
}

#[tokio::test]
async fn test_cancellation_mid_batch_preserves_completed_chunk_in_cache() {
    let srv = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();

    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(move |_: &wiremock::Request| {
            if calls_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_json(json!([["第一块已缓存"]]))
            } else {
                cancel_trigger.cancel();
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(5))
                    .set_body_json(json!([["不应返回"]]))
            }
        })
        .mount(&srv)
        .await;

    let store = Arc::new(InMemoryTestStore::default());
    let mut g2 = google2_cfg("g2", &srv.uri());
    g2.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 1,
        max_chars: 1000,
    });
    let engine = TranslationEngine::new(
        base_config(vec![g2]),
        Arc::<InMemoryTestStore>::clone(&store),
    )
    .expect("engine");

    let err = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec!["first item".to_owned(), "second item".to_owned()],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            cancel,
        )
        .await
        .expect_err("mid-batch cancel must fail");
    assert!(matches!(err, EngineError::Cancelled));
    assert_eq!(
        store.len(),
        1,
        "chunk 1 completed before cancel must remain persisted in store"
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Closed,
        "cancellation must never trip circuit breaker"
    );
}

#[tokio::test]
async fn test_multi_provider_priority_failover_skips_disabled_and_falls_through_500() {
    let srv1 = MockServer::start().await;
    let srv_disabled = MockServer::start().await;
    let srv3 = MockServer::start().await;
    let srv4 = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&srv1)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&srv_disabled)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(500))
        .expect(2)
        .mount(&srv3)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([["四号兜底成功"]])))
        .expect(1)
        .mount(&srv4)
        .await;

    let mut disabled_cfg = google2_cfg("p2-disabled", &srv_disabled.uri());
    disabled_cfg.enabled = false;
    let engine = TranslationEngine::with_clock(
        base_config(vec![
            google2_cfg("p1", &srv1.uri()),
            disabled_cfg,
            google2_cfg("p3", &srv3.uri()),
            google2_cfg("p4", &srv4.uri()),
        ]),
        Arc::new(NoopStore),
        Arc::new(MockClock::new()),
    )
    .expect("engine");

    let item = translate_single(
        &engine,
        "failover chain",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("fourth provider should satisfy request");
    assert_eq!(item.provider_id, "p4");
    assert_eq!(item.text, "四号兜底成功");

    let states = engine.provider_circuit_states();
    assert_eq!(states[0].0, CircuitBreakerStateKind::Open);
    assert_eq!(states[1].0, CircuitBreakerStateKind::Closed);
    assert_eq!(states[2].0, CircuitBreakerStateKind::Closed);
    assert_eq!(states[3].0, CircuitBreakerStateKind::Closed);
}

#[tokio::test]
async fn test_update_config_fingerprint_diff_proxy_and_glossary_cache_isolation() {
    let srv_a = MockServer::start().await;
    let srv_b = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&srv_a)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&srv_b)
        .await;

    let clock = Arc::new(MockClock::new());
    let cfg_a = google2_cfg("p-unchanged", &srv_a.uri());
    let cfg_b = google2_cfg("p-changed", &srv_b.uri());
    let engine = TranslationEngine::with_clock(
        base_config(vec![cfg_a.clone(), cfg_b.clone()]),
        Arc::new(NoopStore),
        Arc::<MockClock>::clone(&clock),
    )
    .expect("engine");

    // Trip both providers Open.
    let _ = translate_single(
        &engine,
        "trip both",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open
    );
    assert_eq!(
        engine.provider_circuit_states()[1].0,
        CircuitBreakerStateKind::Open
    );

    // Change only p-changed's api_key and add p-new; p-unchanged stays Open!
    let mut cfg_b_mod = cfg_b;
    cfg_b_mod.api_key = Some("rotated-key".to_owned());
    let cfg_new = google2_cfg("p-new", &srv_b.uri());
    let resets = engine
        .update_config(base_config(vec![cfg_a.clone(), cfg_b_mod.clone(), cfg_new]))
        .expect("update_config");
    assert_eq!(resets, vec!["p-changed".to_owned()]);
    let states = engine.provider_circuit_states();
    assert_eq!(states[0].0, CircuitBreakerStateKind::Open);
    assert_eq!(states[1].0, CircuitBreakerStateKind::Closed);
    assert_eq!(states[2].0, CircuitBreakerStateKind::Closed);

    // Changing network.proxy changes fingerprint of p-unchanged and resets it too.
    let mut with_proxy = base_config(vec![cfg_a, cfg_b_mod]);
    with_proxy.network.proxy = Some("http://127.0.0.1:7890".to_owned());
    let proxy_resets = engine.update_config(with_proxy).expect("proxy update");
    assert_eq!(
        proxy_resets,
        vec!["p-unchanged".to_owned(), "p-changed".to_owned()]
    );
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Closed
    );
}

#[tokio::test]
async fn test_store_put_batch_error_degrades_gracefully_and_google2_html_entities_roundtrip() {
    #[derive(Debug)]
    struct FailingWriteStore;
    impl TranslationStore for FailingWriteStore {
        fn get_batch<'a>(
            &'a self,
            keys: &'a [rstrans_engine::StoreKeyRef<'a>],
        ) -> BoxFuture<'a, Result<Vec<Option<String>>, EngineError>> {
            let len = keys.len();
            Box::pin(async move { Ok(vec![None; len]) })
        }
        fn put_batch(&self, _entries: Vec<StoreEntry>) -> BoxFuture<'_, Result<(), EngineError>> {
            Box::pin(async { Err(EngineError::Store("disk full".to_owned())) })
        }
    }

    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().expect("json");
            let items: Vec<String> = body[0][0]
                .as_array()
                .expect("items")
                .iter()
                .map(|v| format!("译文 {}", v.as_str().unwrap_or_default()))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!([items]))
        })
        .expect(2)
        .mount(&srv)
        .await;

    let mut g2 = google2_cfg("g2", &srv.uri());
    g2.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 10,
        max_chars: 40,
    });
    let engine =
        TranslationEngine::new(base_config(vec![g2]), Arc::new(FailingWriteStore)).expect("engine");

    let batch = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec![
                    "Check <Vec<T>> & `a < b`\r\nline2".to_owned(),
                    "Second chunk item with enough characters to split".to_owned(),
                ],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("put_batch failure must degrade gracefully");
    assert_eq!(batch.items[0].text, "译文 Check <Vec<T>> & `a < b`\nline2");
    assert_eq!(
        batch.items[1].text,
        "译文 Second chunk item with enough characters to split"
    );
}

#[tokio::test]
async fn test_bing_edge_batch_chunking() {
    // Bing EdgeJwt chunk splitting via TranslationEngine (5 items, max_items=2 -> 3 chunks).
    let edge_srv = MockServer::start().await;
    let chunk_sizes = Arc::new(Mutex::new(Vec::<usize>::new()));
    let cs_bg = Arc::clone(&chunk_sizes);
    Mock::given(method("GET"))
        .and(path("/translate/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_string("edge-jwt"))
        .expect(1)
        .mount(&edge_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate"))
        .respond_with(move |req: &wiremock::Request| {
            let items: Vec<serde_json::Value> = req.body_json().expect("json items");
            cs_bg.lock().expect("chunk_sizes").push(items.len());
            let resp: Vec<serde_json::Value> = items
                .iter()
                .map(|it| {
                    let t = it["Text"].as_str().unwrap_or_default();
                    json!({ "translations": [{ "text": format!("B:{t}") }] })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(resp)
        })
        .expect(3)
        .mount(&edge_srv)
        .await;

    let mut b_cfg = bing_cfg("bing", &edge_srv.uri());
    b_cfg.batch = Some(rstrans_protocol::config::BatchConfig {
        max_items: 2,
        max_chars: 5000,
    });
    let engine =
        TranslationEngine::new(base_config(vec![b_cfg]), Arc::new(NoopStore)).expect("engine");
    let res = engine
        .translate_batch(
            BatchTranslateRequest {
                items: vec![
                    "one".to_owned(),
                    "two".to_owned(),
                    "three".to_owned(),
                    "four".to_owned(),
                    "five".to_owned(),
                ],
                source_lang: Some("en".to_owned()),
                target_lang: Some("zh-CN".to_owned()),
                skip_target_lang: SkipTargetLang::Disabled,
                mode: rstrans_engine::TranslateMode::Standard,
            },
            CancellationToken::new(),
        )
        .await
        .expect("bing edge chunked batch");
    assert_eq!(*chunk_sizes.lock().expect("sizes"), vec![2, 2, 1]);
    assert_eq!(res.items[4].text, "B:five");
}

#[tokio::test]
async fn test_bing_web_v3_sequential_iid_caching() {
    // Bing WebV3 caches /translator auth and increments IID sequence across items.
    let web_srv = MockServer::start().await;
    let iids = Arc::new(Mutex::new(Vec::<String>::new()));
    let iids_bg = Arc::clone(&iids);
    Mock::given(method("GET"))
        .and(path("/translator"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"IG:"IGSEQ" data-iid="translator.5028" params_AbusePreventionHelper = [1,"tok",3600000]"#,
        ))
        .expect(1)
        .mount(&web_srv)
        .await;
    Mock::given(method("POST"))
        .and(path("/ttranslatev3"))
        .respond_with(move |req: &wiremock::Request| {
            let iid = req
                .url
                .query_pairs()
                .find(|(k, _)| k == "IID")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            iids_bg.lock().expect("iids").push(iid);
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "translations": [{ "text": "译" }] }]))
        })
        .expect(3)
        .mount(&web_srv)
        .await;

    let web_p = rstrans_engine::providers::bing::BingProvider::with_web_url(
        "bing-web".to_owned(),
        format!("{}/translator", web_srv.uri()),
        None,
        5_000,
    )
    .expect("web provider");
    let out = web_p
        .translate_batch(
            &["a", "b", "c"],
            "auto",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("web batch");
    assert_eq!(out, vec!["译", "译", "译"]);
    assert_eq!(
        *iids.lock().expect("iids"),
        vec![
            "translator.5028.1".to_owned(),
            "translator.5028.2".to_owned(),
            "translator.5028.3".to_owned(),
        ]
    );
}

#[tokio::test]
async fn test_update_config_concurrency_change_rebuilds_rate_limiter_and_glossary_invalidates_cache()
 {
    let srv = MockServer::start().await;
    let arrival_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let arrivals_bg = Arc::clone(&arrival_times);

    Mock::given(method("POST"))
        .and(path("/v1/translateHtml"))
        .respond_with(move |_: &wiremock::Request| {
            arrivals_bg.lock().expect("arrivals").push(Instant::now());
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(json!([["并发译文"]]))
        })
        .mount(&srv)
        .await;

    let mut cfg = google2_cfg("g2", &srv.uri());
    cfg.rate_limit = Some(RateLimitConfig {
        max_concurrency: 1,
        requests_per_sec: 100.0,
        burst: 10,
    });
    let store = Arc::new(InMemoryTestStore::default());
    let engine = TranslationEngine::new(
        base_config(vec![cfg.clone()]),
        Arc::<InMemoryTestStore>::clone(&store),
    )
    .expect("engine");

    // Raise max_concurrency to 3 via update_config; limiter rebuilds without resetting circuit.
    cfg.rate_limit = Some(RateLimitConfig {
        max_concurrency: 3,
        requests_per_sec: 100.0,
        burst: 10,
    });
    let mut updated = base_config(vec![cfg.clone()]);
    updated.glossary = GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: false,
        do_not_translate: vec!["Widget".to_owned()],
        terms: BTreeMap::new(),
    };
    let resets = engine.update_config(updated).expect("update_config");
    assert_eq!(resets, Vec::<String>::new());

    let (r1, r2, r3) = tokio::join!(
        translate_single(
            &engine,
            "first unique",
            Some("en"),
            Some("zh-CN"),
            SkipTargetLang::Disabled,
            CancellationToken::new(),
        ),
        translate_single(
            &engine,
            "second unique",
            Some("en"),
            Some("zh-CN"),
            SkipTargetLang::Disabled,
            CancellationToken::new(),
        ),
        translate_single(
            &engine,
            "third unique",
            Some("en"),
            Some("zh-CN"),
            SkipTargetLang::Disabled,
            CancellationToken::new(),
        ),
    );
    assert_eq!(r1.expect("r1").text, "并发译文");
    assert_eq!(r2.expect("r2").text, "并发译文");
    assert_eq!(r3.expect("r3").text, "并发译文");
    {
        let times = arrival_times.lock().expect("arrivals");
        assert_eq!(times.len(), 3, "expected 3 requests");
        let spread = times[2].saturating_duration_since(times[0]);
        assert!(
            spread < Duration::from_millis(180),
            "rebuilt limiter with max_concurrency=3 should dispatch all 3 requests concurrently (spread={spread:?})"
        );
    }

    // Changing glossary hash must isolate cache from earlier entry.
    let mut g_changed = base_config(vec![cfg]);
    g_changed.glossary = GlossaryConfig {
        enabled: true,
        use_builtin_tech_terms: true,
        do_not_translate: Vec::new(),
        terms: BTreeMap::new(),
    };
    engine.update_config(g_changed).expect("glossary update");
    let fresh = translate_single(
        &engine,
        "first unique",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("fresh translation after glossary change");
    assert!(
        !fresh.from_cache,
        "glossary change must bypass old cache entry"
    );
}

#[tokio::test]
async fn test_google_gtx_at_clients5_three_stage_fallback_and_at_short_circuit() {
    // Stage 1: gtx 429 -> at 200 succeeds without touching clients5.
    let gtx1 = MockServer::start().await;
    let c5_1 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&gtx1)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "at"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sentences": [{ "trans": "AT成功" }]
        })))
        .expect(1)
        .mount(&gtx1)
        .await;
    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&c5_1)
        .await;

    let p1 = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google".to_owned(),
        &gtx1.uri(),
        Some(&c5_1.uri()),
        None,
        5_000,
    )
    .expect("p1");
    let out1 = p1
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("at fallback succeeds");
    assert_eq!(out1, vec!["AT成功"]);

    // Stage 2: gtx 429 -> at 429 -> clients5 200 succeeds.
    let gtx2 = MockServer::start().await;
    let c5_2 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "gtx"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&gtx2)
        .await;
    Mock::given(method("POST"))
        .and(path("/translate_a/single"))
        .and(query_param("client", "at"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&gtx2)
        .await;
    Mock::given(method("GET"))
        .and(path("/translate_a/t"))
        .and(query_param("client", "dict-chrome-ex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(["C5兜底"])))
        .expect(1)
        .mount(&c5_2)
        .await;

    let p2 = rstrans_engine::providers::google::GoogleProvider::with_at_and_fallback(
        "google".to_owned(),
        &gtx2.uri(),
        Some(&c5_2.uri()),
        None,
        5_000,
    )
    .expect("p2");
    let out2 = p2
        .translate_batch(
            &["hello"],
            "en",
            "zh-CN",
            None,
            rstrans_engine::TranslateMode::Standard,
            CancellationToken::new(),
        )
        .await
        .expect("clients5 fallback succeeds");
    assert_eq!(out2, vec!["C5兜底"]);
}

#[tokio::test]
async fn test_openai_end_to_end_prose_fenced_placeholder_restore_and_401_trip() {
    let srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": concat!(
                        "<think>analyze placeholders</think>\n",
                        "Here is the translation:\n```json\n",
                        r#"{"translations":["调用 __ rst 0 __ 并访问 __RST1__"]}"#,
                        "\n```\nDone!"
                    )
                }
            }]
        })))
        .expect(1)
        .mount(&srv)
        .await;

    let engine = TranslationEngine::with_clock(
        base_config(vec![openai_cfg(
            "oa",
            &format!("{}/v1", srv.uri()),
            Some("sk-test"),
        )]),
        Arc::new(NoopStore),
        Arc::new(MockClock::new()),
    )
    .expect("engine");

    let item = translate_single(
        &engine,
        "Call `init()` and visit https://example.com/docs",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect("prose-wrapped fenced JSON with placeholders must succeed");
    assert_eq!(item.text, "调用 `init()` 并访问 https://example.com/docs");

    // Subsequent 401 surfaces Unauthorized401 and trips circuit Open immediately.
    srv.reset().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&srv)
        .await;
    let err = translate_single(
        &engine,
        "Trigger 401",
        Some("en"),
        Some("zh-CN"),
        SkipTargetLang::Disabled,
        CancellationToken::new(),
    )
    .await
    .expect_err("401 must fail");
    assert!(matches!(err, EngineError::Unauthorized401));
    assert_eq!(
        engine.provider_circuit_states()[0].0,
        CircuitBreakerStateKind::Open
    );
}
