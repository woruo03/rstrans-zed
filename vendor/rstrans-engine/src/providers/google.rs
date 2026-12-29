//! Google Translate legacy v1 (`translate_a/single`) provider adapter with
//! automatic `client=at` (POST) and `clients5.google.com/translate_a/t` fallbacks on CAPTCHA/429.

use reqwest::Client;
use rstrans_protocol::config::{BatchConfig, ProviderType, RateLimitConfig};
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::providers::{
    TranslateMode, TranslationProvider, append_path_segment, build_http_client_for_url,
    ensure_non_empty_translations, normalize_base_url, normalize_source_lang, push_form_component,
    send_checked_text,
};
use crate::store::BoxFuture;

/// Default base URL for Google Translate.
pub(crate) const DEFAULT_BASE_URL: &str = "https://translate.googleapis.com";

/// Fallback base URL (`dict-chrome-ex`) used when `gtx` and `at` hit CAPTCHA/429.
const DEFAULT_FALLBACK_BASE_URL: &str = "https://clients5.google.com";

const ANDROID_TRANSLATE_UA: &str =
    "AndroidTranslate/5.3.0.RC02.130475354-53000263 5.1 phone TRANSLATE_OPM5_TEST_1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtFallback {
    Enabled,
    Disabled,
}

/// Google Translate `GET /translate_a/single` backend.
#[derive(Debug)]
pub struct GoogleProvider {
    id: String,
    endpoint: String,
    fallback_endpoint: Option<String>,
    at_fallback: AtFallback,
    client: Client,
}

impl GoogleProvider {
    /// Construct a new [`GoogleProvider`] targeting `{base_url}/translate_a/single`.
    ///
    /// When `base_url` matches the default `https://translate.googleapis.com`, automatic
    /// fallbacks to `POST /translate_a/single?client=at&dt=t&dj=1` and
    /// `https://clients5.google.com/translate_a/t?client=dict-chrome-ex` are enabled
    /// in case the primary `gtx` endpoint returns a CAPTCHA or 429 on shared/proxy IPs.
    pub fn new(
        id: String,
        base_url: &str,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        let normalized = normalize_base_url(base_url);
        let is_default = normalized.eq_ignore_ascii_case(DEFAULT_BASE_URL);
        let fallback_base = is_default.then_some(DEFAULT_FALLBACK_BASE_URL);
        let at_fallback = if is_default {
            AtFallback::Enabled
        } else {
            AtFallback::Disabled
        };
        Self::with_options(
            id,
            &normalized,
            fallback_base,
            at_fallback,
            proxy,
            timeout_ms,
        )
    }

    /// Construct a [`GoogleProvider`] with an explicit optional `clients5` fallback base URL.
    #[cfg(feature = "test-util")]
    pub fn with_fallback(
        id: String,
        base_url: &str,
        fallback_base_url: Option<&str>,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        Self::with_options(
            id,
            base_url,
            fallback_base_url,
            AtFallback::Disabled,
            proxy,
            timeout_ms,
        )
    }

    /// Construct a [`GoogleProvider`] with both `client=at` and `clients5` fallbacks enabled.
    #[cfg(feature = "test-util")]
    pub fn with_at_and_fallback(
        id: String,
        base_url: &str,
        fallback_base_url: Option<&str>,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        Self::with_options(
            id,
            base_url,
            fallback_base_url,
            AtFallback::Enabled,
            proxy,
            timeout_ms,
        )
    }

    fn with_options(
        id: String,
        base_url: &str,
        fallback_base_url: Option<&str>,
        at_fallback: AtFallback,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        let endpoint = append_path_segment(&normalize_base_url(base_url), "/translate_a/single");
        let fallback_endpoint = fallback_base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|b| append_path_segment(&normalize_base_url(b), "/translate_a/t"));
        let client = build_http_client_for_url(&endpoint, proxy, timeout_ms)?;
        Ok(Self {
            id,
            endpoint,
            fallback_endpoint,
            at_fallback,
            client,
        })
    }

    async fn translate_via_gtx(
        &self,
        text: &str,
        src: &str,
        target_lang: &str,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let req = self.client.get(&self.endpoint).query(&[
            ("client", "gtx"),
            ("sl", src),
            ("tl", target_lang),
            ("dt", "t"),
            ("q", text),
        ]);
        let body = send_checked_text(req, cancel).await?;
        parse_google_response(&body)
    }

    async fn translate_via_at(
        &self,
        text: &str,
        src: &str,
        target_lang: &str,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let mut form_body = String::with_capacity(percent_encoded_len(text).saturating_add(2));
        form_body.push_str("q=");
        push_form_component(&mut form_body, text);
        let req = self
            .client
            .post(&self.endpoint)
            .query(&[
                ("client", "at"),
                ("sl", src),
                ("tl", target_lang),
                ("dt", "t"),
                ("dj", "1"),
            ])
            .header(reqwest::header::USER_AGENT, ANDROID_TRANSLATE_UA)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form_body);
        let body = send_checked_text(req, cancel).await?;
        parse_google_dj_response(&body)
    }

    async fn translate_via_clients5(
        &self,
        fallback_url: &str,
        text: &str,
        src: &str,
        target_lang: &str,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let req = self.client.get(fallback_url).query(&[
            ("client", "dict-chrome-ex"),
            ("sl", src),
            ("tl", target_lang),
            ("q", text),
        ]);
        let body = send_checked_text(req, cancel).await?;
        parse_clients5_response(&body)
    }

    async fn translate_one(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        if text.is_empty() {
            return Ok(String::new());
        }
        let src = normalize_source_lang(source_lang);
        let tgt = target_lang.trim();

        let is_oversized_get = percent_encoded_len(text) > 1800;
        if self.at_fallback == AtFallback::Enabled && is_oversized_get {
            return self.translate_via_at(text, src, tgt, cancel).await;
        }

        let gtx_err = match self.translate_via_gtx(text, src, tgt, cancel).await {
            Ok(translated) => return Ok(translated),
            Err(
                err @ (EngineError::CaptchaDetected
                | EngineError::RateLimited429 { .. }
                | EngineError::QuotaForbidden403
                | EngineError::HttpStatus { status: 414, .. }),
            ) => err,
            Err(err) => return Err(err),
        };
        let gtx_was_414 = matches!(gtx_err, EngineError::HttpStatus { status: 414, .. });

        let mut best_err = if self.at_fallback == AtFallback::Enabled {
            tracing::debug!(
                provider = %self.id,
                error = %gtx_err,
                "google gtx blocked; trying client=at POST fallback"
            );
            match self.translate_via_at(text, src, tgt, cancel).await {
                Ok(translated) => return Ok(translated),
                Err(EngineError::Cancelled) => return Err(EngineError::Cancelled),
                Err(at_err) => merge_fallback_error(gtx_err, at_err),
            }
        } else {
            gtx_err
        };

        if !is_oversized_get
            && !gtx_was_414
            && let Some(fallback_url) = self.fallback_endpoint.as_deref()
        {
            tracing::debug!(
                provider = %self.id,
                error = %best_err,
                "google falling back to clients5 dict-chrome-ex"
            );
            match self
                .translate_via_clients5(fallback_url, text, src, tgt, cancel)
                .await
            {
                Ok(translated) => Ok(translated),
                Err(EngineError::Cancelled) => Err(EngineError::Cancelled),
                Err(fallback_err) => {
                    best_err = merge_fallback_error(best_err, fallback_err);
                    Err(best_err)
                }
            }
        } else {
            Err(best_err)
        }
    }
}

impl TranslationProvider for GoogleProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Google
    }

    fn protection_style(&self) -> ProtectionStyle {
        ProtectionStyle::OpaqueToken
    }

    fn default_batch(&self) -> BatchConfig {
        BatchConfig {
            max_items: 1,
            max_chars: 1800,
        }
    }

    fn max_items_cap(&self) -> Option<usize> {
        Some(1)
    }

    fn batch_item_cost(&self, item: &str) -> usize {
        percent_encoded_len(item)
    }

    fn default_rate_limit(&self) -> RateLimitConfig {
        RateLimitConfig {
            max_concurrency: 1,
            requests_per_sec: 2.0,
            burst: 4,
        }
    }

    fn translate_batch<'a>(
        &'a self,
        items: &'a [&'a str],
        source_lang: &'a str,
        target_lang: &'a str,
        _glossary_prompt: Option<&'a str>,
        _mode: TranslateMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<String>, EngineError>> {
        Box::pin(async move {
            let mut results = Vec::with_capacity(items.len());
            for item in items {
                // Zero retries on 429/CAPTCHA/403; abort batch immediately on any error.
                let translated = self
                    .translate_one(item, source_lang, target_lang, &cancel)
                    .await?;
                results.push(translated);
            }
            ensure_non_empty_translations("google", items, results)
        })
    }
}

fn parse_google_response(body: &str) -> Result<String, EngineError> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| EngineError::InvalidResponse(format!("invalid google JSON: {err}")))?;

    let segments = root
        .get(0)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            EngineError::InvalidResponse("google response missing segment array at [0]".to_owned())
        })?;

    let mut out = String::new();
    for seg in segments {
        if let Some(piece) = seg.get(0).and_then(serde_json::Value::as_str) {
            out.push_str(piece);
        }
    }
    if out.is_empty() {
        return Err(EngineError::InvalidResponse(
            "google response contained no translatable string segments".to_owned(),
        ));
    }
    Ok(out)
}

/// Parse `POST /translate_a/single?client=at&dt=t&dj=1` JSON object responses:
/// `{"sentences":[{"trans":"你好世界","orig":"Hello world"}]}`.
fn parse_google_dj_response(body: &str) -> Result<String, EngineError> {
    let root: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| EngineError::InvalidResponse(format!("invalid google dj JSON: {err}")))?;

    let sentences = root
        .get("sentences")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            EngineError::InvalidResponse("google dj response missing sentences array".to_owned())
        })?;

    let mut out = String::new();
    for sentence in sentences {
        if let Some(trans) = sentence.get("trans").and_then(serde_json::Value::as_str) {
            out.push_str(trans);
        }
    }
    if out.is_empty() {
        return Err(EngineError::InvalidResponse(
            "google dj response contained no translated sentences".to_owned(),
        ));
    }
    Ok(out)
}

/// Parse `clients5.google.com/translate_a/t?client=dict-chrome-ex` responses:
/// - explicit `sl`: `["translated"]`
/// - `sl=auto`: `[["translated", "detected_lang"]]`
fn parse_clients5_response(body: &str) -> Result<String, EngineError> {
    let root: serde_json::Value = serde_json::from_str(body).map_err(|err| {
        EngineError::InvalidResponse(format!("invalid google clients5 JSON: {err}"))
    })?;

    let entries = root.as_array().ok_or_else(|| {
        EngineError::InvalidResponse("google clients5 response root is not an array".to_owned())
    })?;

    let mut out = String::new();
    for entry in entries {
        if let Some(s) = entry.as_str() {
            out.push_str(s);
        } else if let Some(s) = entry
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(serde_json::Value::as_str)
        {
            out.push_str(s);
        }
    }
    if out.is_empty() {
        return Err(EngineError::InvalidResponse(
            "google clients5 response contained no translated text".to_owned(),
        ));
    }
    Ok(out)
}

/// Retain the most informative rate-limit/block error and longest `Retry-After` across fallbacks.
fn merge_fallback_error(prev: EngineError, next: EngineError) -> EngineError {
    let priority = |err: &EngineError| match err {
        EngineError::RateLimited429 {
            retry_after: Some(_),
        } => 5_u8,
        EngineError::CaptchaDetected => 4,
        EngineError::RateLimited429 { retry_after: None } => 3,
        EngineError::QuotaForbidden403 => 2,
        EngineError::HttpStatus { status: 414, .. } => 0,
        _ => 1,
    };

    match (&prev, &next) {
        (
            EngineError::RateLimited429 { retry_after: a },
            EngineError::RateLimited429 { retry_after: b },
        ) => EngineError::RateLimited429 {
            retry_after: (*a).max(*b),
        },
        _ if priority(&next) > priority(&prev) => next,
        _ => prev,
    }
}

/// Compute the percent-encoded byte length of `text` as sent in an HTTP GET query string.
pub(crate) fn percent_encoded_len(text: &str) -> usize {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                1
            } else {
                3
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn parse_google_gtx_dj_and_clients5_responses() {
        assert_eq!(
            parse_google_response(r#"[[["你好","Hello",null,null,1],["世界"," world"]]]"#)
                .expect("gtx response"),
            "你好世界",
            "gtx parser should concatenate all segment translations"
        );
        assert_eq!(
            parse_google_dj_response(r#"{"sentences":[{"trans":"第一句"},{"trans":"第二句"}]}"#)
                .expect("dj response"),
            "第一句第二句",
            "dj parser should concatenate sentence trans fields"
        );
        assert_eq!(
            parse_clients5_response(r#"["直接结果"]"#).expect("clients5 explicit sl"),
            "直接结果",
            "clients5 flat string array should parse"
        );
        assert_eq!(
            parse_clients5_response(r#"[["自动检测结果","en"]]"#).expect("clients5 auto sl"),
            "自动检测结果",
            "clients5 nested [text, lang] array should parse"
        );

        assert!(
            parse_google_response("[[[null]]]").is_err(),
            "gtx with no string segments must fail"
        );
        assert!(
            parse_google_dj_response(r#"{"sentences":[{}]}"#).is_err(),
            "dj with no trans fields must fail"
        );
        assert!(
            parse_clients5_response("[123]").is_err(),
            "clients5 with non-string entries must fail"
        );
    }

    #[test]
    fn merge_fallback_error_prefers_highest_severity_and_longest_retry_after() {
        let merged = merge_fallback_error(
            EngineError::RateLimited429 {
                retry_after: Some(Duration::from_secs(10)),
            },
            EngineError::RateLimited429 {
                retry_after: Some(Duration::from_secs(25)),
            },
        );
        assert_eq!(
            merged.retry_after(),
            Some(Duration::from_secs(25)),
            "should keep longest Retry-After across 429 fallbacks"
        );

        let captcha_wins =
            merge_fallback_error(EngineError::QuotaForbidden403, EngineError::CaptchaDetected);
        assert!(
            matches!(captcha_wins, EngineError::CaptchaDetected),
            "captcha should outrank 403, got {captcha_wins:?}"
        );

        let err_503_wins = merge_fallback_error(
            EngineError::HttpStatus {
                status: 414,
                body: "too long".to_owned(),
            },
            EngineError::HttpStatus {
                status: 503,
                body: "down".to_owned(),
            },
        );
        assert!(
            matches!(err_503_wins, EngineError::HttpStatus { status: 503, .. }),
            "503 should outrank 414, got {err_503_wins:?}"
        );

        let captcha_beats_bare_429 = merge_fallback_error(
            EngineError::RateLimited429 { retry_after: None },
            EngineError::CaptchaDetected,
        );
        assert!(
            matches!(captcha_beats_bare_429, EngineError::CaptchaDetected),
            "CaptchaDetected should outrank 429 without Retry-After, got {captcha_beats_bare_429:?}"
        );
    }

    #[test]
    fn percent_encoded_len_counts_unreserved_as_1_and_encoded_bytes_as_3() {
        assert_eq!(
            percent_encoded_len("abc-_.~09"),
            9,
            "unreserved ASCII characters stay 1 byte each"
        );
        assert_eq!(
            percent_encoded_len("a b"),
            5,
            "space encodes to %20 (3 bytes)"
        );
        assert_eq!(
            percent_encoded_len("中"),
            9,
            "3-byte UTF-8 character encodes to 9 bytes"
        );
    }

    #[tokio::test]
    async fn gtx_414_uri_too_long_falls_back_to_post_client_at() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "gtx"))
            .respond_with(ResponseTemplate::new(414).set_body_string("URI Too Long"))
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "at"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sentences": [{ "trans": "超长文本通过 POST 回退成功" }]
            })))
            .expect(1)
            .mount(&mock)
            .await;

        let provider = GoogleProvider::with_options(
            "google".to_owned(),
            &mock.uri(),
            None,
            AtFallback::Enabled,
            None,
            5_000,
        )
        .expect("provider");
        let translated = provider
            .translate_one("very long text", "auto", "zh-CN", &CancellationToken::new())
            .await
            .expect("POST client=at fallback should succeed on 414");
        assert_eq!(
            translated, "超长文本通过 POST 回退成功",
            "expected POST client=at fallback translation"
        );
    }

    #[test]
    fn constructor_enables_fallbacks_only_for_default_url_and_parsers_handle_malformed() {
        let default_p = GoogleProvider::new(
            "g-def".to_owned(),
            "HTTPS://TRANSLATE.GOOGLEAPIS.COM/",
            None,
            5_000,
        )
        .expect("default google");
        assert_eq!(default_p.at_fallback, AtFallback::Enabled);
        assert!(default_p.fallback_endpoint.is_some());
        assert_eq!(default_p.batch_item_cost("a b"), 5);
        assert_eq!(default_p.max_items_cap(), Some(1));

        let custom_p = GoogleProvider::new(
            "g-custom".to_owned(),
            "https://mirror.example.com",
            None,
            5_000,
        )
        .expect("custom google");
        assert_eq!(custom_p.at_fallback, AtFallback::Disabled);
        assert_eq!(custom_p.fallback_endpoint, None);

        // Mixed null + string segments concatenate valid strings cleanly.
        assert_eq!(
            parse_google_response(r#"[[[null,"x"],["有效","y"]]]"#).expect("mixed gtx"),
            "有效"
        );
        assert_eq!(
            parse_google_dj_response(r#"{"sentences":[{"orig":"x"},{"trans":"句"}]}"#)
                .expect("mixed dj"),
            "句"
        );
        assert_eq!(
            parse_clients5_response(r#"[123,["甲","en"],"乙"]"#).expect("mixed clients5"),
            "甲乙"
        );

        for bad in ["not-json", "{}", "[]", "[123]"] {
            assert!(parse_google_response(bad).is_err(), "gtx rejects {bad}");
        }
        for bad in ["not-json", "[]", "{}"] {
            assert!(parse_google_dj_response(bad).is_err(), "dj rejects {bad}");
        }
        for bad in ["not-json", "{}", "[]"] {
            assert!(
                parse_clients5_response(bad).is_err(),
                "clients5 rejects {bad}"
            );
        }
    }

    #[tokio::test]
    async fn gtx_500_invalid_json_timeout_and_empty_text_behavior() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let gtx = MockServer::start().await;
        let c5 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "at"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&gtx)
            .await;
        Mock::given(method("GET"))
            .and(path("/translate_a/t"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&c5)
            .await;

        let provider = GoogleProvider::with_options(
            "g".to_owned(),
            &gtx.uri(),
            Some(&c5.uri()),
            AtFallback::Enabled,
            None,
            600,
        )
        .expect("provider");

        // Empty text returns Ok("") with 0 HTTP calls.
        let empty = provider
            .translate_one("", "auto", "zh-CN", &CancellationToken::new())
            .await
            .expect("empty input fast-path");
        assert_eq!(empty, "");

        // 500 does NOT trigger at or clients5 fallback.
        Mock::given(method("GET"))
            .and(path("/translate_a/single"))
            .and(query_param("q", "err500"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .expect(1)
            .mount(&gtx)
            .await;
        let err500 = provider
            .translate_one("err500", "AUTO", "zh-CN", &CancellationToken::new())
            .await
            .expect_err("500 must fail");
        assert!(matches!(
            err500,
            EngineError::HttpStatus { status: 500, .. }
        ));

        // Invalid JSON does NOT trigger fallback.
        Mock::given(method("GET"))
            .and(path("/translate_a/single"))
            .and(query_param("q", "badjson"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not-json"))
            .expect(1)
            .mount(&gtx)
            .await;
        let err_json = provider
            .translate_one("badjson", "", "zh-CN", &CancellationToken::new())
            .await
            .expect_err("bad JSON must fail");
        assert!(matches!(err_json, EngineError::InvalidResponse(_)));

        // Timeout does NOT trigger fallback.
        Mock::given(method("GET"))
            .and(path("/translate_a/single"))
            .and(query_param("q", "slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(900)))
            .expect(1)
            .mount(&gtx)
            .await;
        let err_to = provider
            .translate_one("slow", "en", "zh-CN", &CancellationToken::new())
            .await
            .expect_err("slow request must time out");
        assert!(matches!(err_to, EngineError::Timeout));
    }

    #[tokio::test]
    async fn gtx_403_falls_back_to_at_post_with_android_ua_and_form_body() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "gtx"))
            .and(query_param("sl", "auto"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&srv)
            .await;
        Mock::given(method("POST"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "at"))
            .and(query_param("dj", "1"))
            .and(header("user-agent", ANDROID_TRANSLATE_UA))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .respond_with(|req: &wiremock::Request| {
                let body = String::from_utf8_lossy(&req.body);
                assert_eq!(body, "q=hello+world+%26+you");
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "sentences": [{ "trans": "你好世界与你" }]
                }))
            })
            .expect(1)
            .mount(&srv)
            .await;

        let provider = GoogleProvider::with_options(
            "g".to_owned(),
            &srv.uri(),
            None,
            AtFallback::Enabled,
            None,
            5_000,
        )
        .expect("provider");
        let out = provider
            .translate_one(
                "hello world & you",
                "   ",
                "zh-CN",
                &CancellationToken::new(),
            )
            .await
            .expect("403 should fall back to client=at POST");
        assert_eq!(out, "你好世界与你");
    }

    #[tokio::test]
    async fn cancellation_during_at_fallback_stops_before_clients5() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let gtx = MockServer::start().await;
        let c5 = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "gtx"))
            .respond_with(ResponseTemplate::new(429))
            .expect(1)
            .mount(&gtx)
            .await;
        Mock::given(method("POST"))
            .and(path("/translate_a/single"))
            .and(query_param("client", "at"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .expect(1)
            .mount(&gtx)
            .await;
        Mock::given(method("GET"))
            .and(path("/translate_a/t"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&c5)
            .await;

        let provider = GoogleProvider::with_options(
            "g".to_owned(),
            &gtx.uri(),
            Some(&c5.uri()),
            AtFallback::Enabled,
            None,
            5_000,
        )
        .expect("provider");
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });

        let err = provider
            .translate_one("cancel me", "en", "zh-CN", &cancel)
            .await
            .expect_err("cancelled fallback must error");
        assert!(matches!(err, EngineError::Cancelled));
    }
}
