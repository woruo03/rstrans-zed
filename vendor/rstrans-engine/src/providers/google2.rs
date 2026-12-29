//! Google Translate v2 (`translateHtml`) provider adapter.

use std::fmt;

use reqwest::Client;
use rstrans_protocol::config::{BatchConfig, ProviderType, RateLimitConfig};
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::providers::{
    TRANSIENT_RETRY_DELAY, TranslateMode, TranslationProvider, append_path_segment,
    build_http_client_for_url, ensure_non_empty_translations, normalize_base_url,
    normalize_source_lang, send_checked_text,
};
use crate::store::BoxFuture;

/// Default base URL for Google Translate v2.
pub(crate) const DEFAULT_BASE_URL: &str = "https://translate-pa.googleapis.com";

/// Google Translate mobile/web `v1/translateHtml` backend.
pub struct Google2Provider {
    id: String,
    endpoint: String,
    api_key: reqwest::header::HeaderValue,
    client: Client,
}

impl fmt::Debug for Google2Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Google2Provider")
            .field("id", &self.id)
            .field("endpoint", &self.endpoint)
            .field("api_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl Google2Provider {
    /// Construct a new [`Google2Provider`] targeting `{base_url}/v1/translateHtml`.
    pub fn new(
        id: String,
        base_url: &str,
        api_key: Option<String>,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        let endpoint = append_path_segment(&normalize_base_url(base_url), "/v1/translateHtml");
        let client = build_http_client_for_url(&endpoint, proxy, timeout_ms)?;
        let resolved_key = api_key
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                EngineError::Config(format!(
                    "provider '{id}' (google2) requires an explicit API key via apiKey or apiKeyEnv"
                ))
            })?;
        let mut api_key = reqwest::header::HeaderValue::from_str(&resolved_key).map_err(|_| {
            EngineError::Config(format!(
                "provider '{id}' (google2) API key contains invalid HTTP header characters"
            ))
        })?;
        api_key.set_sensitive(true);
        Ok(Self {
            id,
            endpoint,
            api_key,
            client,
        })
    }

    async fn send_once(
        &self,
        serialized: &str,
        expected_len: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, EngineError> {
        let req = self
            .client
            .post(&self.endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json+protobuf")
            .header("X-Goog-Api-Key", self.api_key.clone())
            .body(serialized.to_owned());

        let body = send_checked_text(req, cancel).await?;
        let results = parse_google2_response(&body, expected_len)?;
        Ok(results)
    }
}

impl TranslationProvider for Google2Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Google2
    }

    fn protection_style(&self) -> ProtectionStyle {
        ProtectionStyle::HtmlSpan
    }

    fn default_batch(&self) -> BatchConfig {
        BatchConfig {
            max_items: 50,
            max_chars: 5000,
        }
    }

    fn default_rate_limit(&self) -> RateLimitConfig {
        RateLimitConfig {
            max_concurrency: 2,
            requests_per_sec: 3.0,
            burst: 6,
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
            if items.is_empty() {
                return Ok(Vec::new());
            }

            let src = normalize_source_lang(source_lang);
            let tgt = target_lang.trim();
            // Serialize directly from borrowed tuple once before any retry (zero json! DOM alloc).
            let serialized =
                serde_json::to_string(&((items, src, tgt), "wt_lib")).map_err(|err| {
                    EngineError::InvalidResponse(format!(
                        "failed to serialize google2 payload: {err}"
                    ))
                })?;

            let first = self.send_once(&serialized, items.len(), &cancel).await;
            let results = match first {
                Ok(translations) => Ok(translations),
                // Never retry 429, CAPTCHA, 403, 401, cancellation, or Timeout (which would
                // double worst-case stall while holding ProbeGuard and RateLimitPermit).
                Err(err) if matches!(err, EngineError::Timeout) || !err.is_retryable() => Err(err),
                Err(_) => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(EngineError::Cancelled),
                        () = tokio::time::sleep(TRANSIENT_RETRY_DELAY) => {}
                    }
                    self.send_once(&serialized, items.len(), &cancel).await
                }
            }?;
            ensure_non_empty_translations("google2", items, results)
        })
    }
}

/// Parse Google `translateHtml` JSON response `[[["translated1", ...], ...]]` or `[["t1", ...]]`.
fn parse_google2_response(body: &str, expected_len: usize) -> Result<Vec<String>, EngineError> {
    let mut root: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| EngineError::InvalidResponse(format!("invalid google2 JSON: {err}")))?;

    let outer = root
        .get_mut(0)
        .and_then(serde_json::Value::as_array_mut)
        .ok_or_else(|| {
            EngineError::InvalidResponse("google2 response missing outer array at [0]".to_owned())
        })?;

    // Alternate nested shape: [[[["t1", "s1"], ["t2", "s2"], ...]]] (outer.len() == 1, inner.len() == expected_len)
    // Require all inner elements to be arrays so 1-item [[["你好", "en"]]] is never misparsed
    // as 2 translations ["你好", "en"].
    if outer.len() == 1
        && let Some(inner) = outer.first_mut().and_then(serde_json::Value::as_array_mut)
        && inner.len() == expected_len
        && inner.iter().all(serde_json::Value::is_array)
        && let Some(results) = take_google2_entries(inner)
    {
        return Ok(results);
    }

    // Flat string array `[["t1", "t2"]]` or per-item array `[[["t1", ...], ["t2", ...]]]`
    if outer.len() == expected_len
        && let Some(results) = take_google2_entries(outer)
    {
        return Ok(results);
    }

    Err(EngineError::InvalidResponse(format!(
        "google2 response item count mismatch (expected {expected_len})"
    )))
}

fn take_google2_entries(entries: &mut [serde_json::Value]) -> Option<Vec<String>> {
    if !entries.iter().all(is_valid_google2_entry) {
        return None;
    }
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            serde_json::Value::String(s) => out.push(std::mem::take(s)),
            serde_json::Value::Array(arr) => {
                if let Some(serde_json::Value::String(s)) = arr.first_mut() {
                    out.push(std::mem::take(s));
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

fn is_valid_google2_entry(entry: &serde_json::Value) -> bool {
    entry.is_string()
        || entry
            .as_array()
            .and_then(|arr| arr.first())
            .is_some_and(serde_json::Value::is_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_google2_response_supports_flat_nested_and_per_item_shapes() {
        assert_eq!(
            parse_google2_response(r#"[["你好", "世界"]]"#, 2).expect("flat shape"),
            vec!["你好".to_owned(), "世界".to_owned()],
            "flat string array should parse"
        );
        assert_eq!(
            parse_google2_response(r#"[[[["你好", "en"], ["世界", "en"]]]]"#, 2)
                .expect("alternate nested shape"),
            vec!["你好".to_owned(), "世界".to_owned()],
            "alternate nested array shape (outer.len() == 1) should parse"
        );
        assert_eq!(
            parse_google2_response(r#"[[["你好", "en"], ["世界", "en"]]]"#, 2)
                .expect("per-item array shape"),
            vec!["你好".to_owned(), "世界".to_owned()],
            "per-item array shape should extract first string of each item"
        );
        assert_eq!(
            parse_google2_response(r#"[[["单一结果", "en"]]]"#, 1).expect("single nested"),
            vec!["单一结果".to_owned()],
            "single-element nested array should parse"
        );
    }

    #[test]
    fn parse_google2_response_rejects_malformed_and_mismatched_payloads() {
        for (body, expected) in [
            ("not json", 1),
            ("{}", 1),
            ("[[]]", 1),
            (r#"[["only-one"]]"#, 2),
            ("[[123]]", 1),
            (r#"[[["你好", "en"]]]"#, 2),
            (r#"[["ok", null]]"#, 2),
        ] {
            assert!(
                parse_google2_response(body, expected).is_err(),
                "invalid google2 payload should fail: {body}"
            );
        }
        assert_eq!(
            parse_google2_response("[[]]", 0).expect("zero expected items"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn google2_provider_requires_non_empty_api_key_and_redacts_debug() {
        assert!(
            Google2Provider::new("g2".to_owned(), DEFAULT_BASE_URL, None, None, 3000).is_err(),
            "missing api key must fail"
        );
        assert!(
            Google2Provider::new(
                "g2".to_owned(),
                DEFAULT_BASE_URL,
                Some("   ".to_owned()),
                None,
                3000,
            )
            .is_err(),
            "whitespace-only api key must fail"
        );
        let provider = Google2Provider::new(
            "g2".to_owned(),
            DEFAULT_BASE_URL,
            Some("secret-key-123".to_owned()),
            None,
            3000,
        )
        .expect("valid provider");
        let dbg = format!("{provider:?}");
        assert!(
            !dbg.contains("secret-key-123") && dbg.contains("[REDACTED]"),
            "Debug output must redact API key: {dbg}"
        );
        assert!(
            provider.api_key.is_sensitive(),
            "Google2 API key HeaderValue must be marked sensitive"
        );
        let bad_header = Google2Provider::new(
            "g2".to_owned(),
            DEFAULT_BASE_URL,
            Some("bad\u{200b}key".to_owned()),
            None,
            3000,
        );
        assert!(
            matches!(bad_header, Err(EngineError::Config(_))),
            "non-ASCII header chars in apiKey must fail with EngineError::Config"
        );
    }

    #[test]
    fn google2_rejects_control_chars_and_newlines_and_trims_valid_key() {
        for bad_key in [
            "key\nwith-newline",
            "key\rwith-cr",
            "key\0with-nul",
            "key\x07bell",
            "key\x7fdel",
        ] {
            let err = Google2Provider::new(
                "g2".to_owned(),
                DEFAULT_BASE_URL,
                Some(bad_key.to_owned()),
                None,
                3_000,
            )
            .expect_err("control characters in API key must fail");
            assert!(
                matches!(err, EngineError::Config(_)),
                "expected Config error for {bad_key:?}, got {err:?}"
            );
        }

        let trimmed = Google2Provider::new(
            "g2".to_owned(),
            DEFAULT_BASE_URL,
            Some("  valid-trimmed-key  ".to_owned()),
            None,
            3_000,
        )
        .expect("trimmed key should succeed");
        assert_eq!(
            trimmed.api_key.to_str().expect("ascii"),
            "valid-trimmed-key"
        );
        assert!(trimmed.api_key.is_sensitive());
    }

    #[tokio::test]
    async fn google2_classifies_401_403_429_501_505_and_malformed_json_with_zero_retries() {
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let cases = [
            (401_u16, None, "unauth"),
            (403, None, "forbidden"),
            (429, Some("30"), "rate_limit"),
            (400, None, "bad_req"),
            (501, None, "not_impl"),
            (505, None, "http_ver"),
        ];
        for (status, retry_after, label) in cases {
            let srv = MockServer::start().await;
            let mut resp = ResponseTemplate::new(status).set_body_string(label);
            if let Some(ra) = retry_after {
                resp = resp.insert_header("Retry-After", ra);
            }
            Mock::given(method("POST"))
                .and(path("/v1/translateHtml"))
                .respond_with(resp)
                .expect(1)
                .mount(&srv)
                .await;

            let provider = Google2Provider::new(
                "g2".to_owned(),
                &srv.uri(),
                Some("k".to_owned()),
                None,
                5_000,
            )
            .expect("provider");
            let err = provider
                .translate_batch(
                    &["hello"],
                    "en",
                    "zh-CN",
                    None,
                    TranslateMode::Standard,
                    CancellationToken::new(),
                )
                .await
                .expect_err("non-2xx must fail");

            match status {
                401 => assert!(matches!(err, EngineError::Unauthorized401)),
                403 => assert!(matches!(err, EngineError::QuotaForbidden403)),
                429 => assert!(matches!(
                    err,
                    EngineError::RateLimited429 {
                        retry_after: Some(d)
                    } if d == Duration::from_secs(30)
                )),
                s => {
                    assert!(matches!(err, EngineError::HttpStatus { status: got, .. } if got == s));
                }
            }
        }

        // Malformed JSON must fail with zero retries.
        let srv_bad = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/translateHtml"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-valid-json"))
            .expect(1)
            .mount(&srv_bad)
            .await;
        let provider_bad = Google2Provider::new(
            "g2".to_owned(),
            &srv_bad.uri(),
            Some("k".to_owned()),
            None,
            5_000,
        )
        .expect("provider");
        let err = provider_bad
            .translate_batch(
                &["hello"],
                "en",
                "zh-CN",
                None,
                TranslateMode::Standard,
                CancellationToken::new(),
            )
            .await
            .expect_err("malformed json must fail");
        assert!(matches!(err, EngineError::InvalidResponse(_)));
    }

    #[tokio::test]
    async fn google2_5xx_retries_once_and_respects_cancel_during_retry_backoff() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Persistent 502 -> 503 retries once and returns second attempt's error.
        let srv = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        Mock::given(method("POST"))
            .and(path("/v1/translateHtml"))
            .respond_with(move |_: &wiremock::Request| {
                let n = calls_bg.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ResponseTemplate::new(502)
                } else {
                    ResponseTemplate::new(503)
                }
            })
            .expect(2)
            .mount(&srv)
            .await;

        let provider = Google2Provider::new(
            "g2".to_owned(),
            &srv.uri(),
            Some("k".to_owned()),
            None,
            5_000,
        )
        .expect("provider");
        let err = provider
            .translate_batch(
                &["hello"],
                "en",
                "zh-CN",
                None,
                TranslateMode::Standard,
                CancellationToken::new(),
            )
            .await
            .expect_err("two 5xx responses must fail");
        assert!(matches!(err, EngineError::HttpStatus { status: 503, .. }));

        // Cancellation during 200ms retry sleep aborts before issuing 2nd request.
        let srv_cancel = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/translateHtml"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&srv_cancel)
            .await;
        let provider_c = Google2Provider::new(
            "g2".to_owned(),
            &srv_cancel.uri(),
            Some("k".to_owned()),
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
        let c_err = provider_c
            .translate_batch(
                &["hello"],
                "en",
                "zh-CN",
                None,
                TranslateMode::Standard,
                cancel,
            )
            .await
            .expect_err("cancel during retry sleep must fail");
        assert!(matches!(c_err, EngineError::Cancelled));
    }
}
