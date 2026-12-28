//! Translation provider trait, shared HTTP client builder, and CAPTCHA/status classification.

pub mod bing;
pub mod google;
pub mod google2;
pub mod openai;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Client, StatusCode};
use rstrans_protocol::config::{
    BatchConfig, NetworkConfig, ProviderConfig, ProviderType, RateLimitConfig,
};
use tokio_util::sync::CancellationToken;

use crate::circuit::parse_retry_after;
use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::store::{BoxFuture, update_len_prefixed};

const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const MAX_ERROR_BODY_CHARS: usize = 300;
pub(crate) const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Mode controlling provider prompt behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TranslateMode {
    /// Standard code comment, documentation, or prose translation.
    #[default]
    Standard,
}

impl TranslateMode {
    /// Return the stable lowercase wire/cache tag for this mode (`"standard"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
        }
    }
}

/// Dyn-safe trait implemented by each translation backend adapter.
pub trait TranslationProvider: Send + Sync + fmt::Debug {
    /// Unique configured instance ID.
    fn id(&self) -> &str;

    /// Backend protocol type.
    fn provider_type(&self) -> ProviderType;

    /// Placeholder encoding format expected by this backend.
    fn protection_style(&self) -> ProtectionStyle;

    /// Default batch sizing limits when not overridden in config.
    fn default_batch(&self) -> BatchConfig;

    /// Optional hard upper bound on items per batch request (e.g. `Some(1)` for single-item APIs).
    fn max_items_cap(&self) -> Option<usize> {
        None
    }

    /// Default bulkhead/token-bucket settings when not overridden in config.
    fn default_rate_limit(&self) -> RateLimitConfig;

    /// Cost of packing `item` into a batch request (defaults to Unicode scalar count;
    /// GET-based providers override with percent-encoded byte length).
    fn batch_item_cost(&self, item: &str) -> usize {
        item.chars().count()
    }

    /// Translate a batch of already-protected strings from `source_lang` to `target_lang`.
    fn translate_batch<'a>(
        &'a self,
        items: &'a [&'a str],
        source_lang: &'a str,
        target_lang: &'a str,
        glossary_prompt: Option<&'a str>,
        mode: TranslateMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<String>, EngineError>>;
}

#[derive(Clone, Copy)]
pub(crate) enum ProxyPolicy {
    SystemDefault,
    BypassForLocalhost,
}

pub(crate) fn build_http_client_for_url(
    target_url: &str,
    proxy: Option<&str>,
    timeout_ms: u64,
) -> Result<Client, EngineError> {
    let policy = if is_localhost_url(target_url) {
        ProxyPolicy::BypassForLocalhost
    } else {
        ProxyPolicy::SystemDefault
    };
    build_http_client_inner(proxy, timeout_ms, policy)
}

fn build_http_client_inner(
    proxy: Option<&str>,
    timeout_ms: u64,
    policy: ProxyPolicy,
) -> Result<Client, EngineError> {
    let total_timeout = Duration::from_millis(timeout_ms.max(500));
    let connect_timeout = Duration::from_millis(timeout_ms.clamp(500, 5_000));
    let mut builder = Client::builder()
        .user_agent(DEFAULT_USER_AGENT)
        .connect_timeout(connect_timeout)
        .timeout(total_timeout);

    // Always bypass proxy for loopback endpoints so local Ollama/vLLM works with a global proxy.
    if matches!(policy, ProxyPolicy::BypassForLocalhost) {
        builder = builder.no_proxy();
    } else if let Some(proxy_url) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let reqwest_proxy = reqwest::Proxy::all(proxy_url).map_err(|err| {
            EngineError::Config(format!("invalid proxy URL: {}", err.without_url()))
        })?;
        builder = builder.proxy(reqwest_proxy);
    }

    builder
        .build()
        .map_err(|err| EngineError::Config(format!("failed to build HTTP client: {err}")))
}

/// Return whether `url` targets a `bing.com` host (or subdomain of `bing.com`).
pub(crate) fn is_bing_web_host(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("bing.com")
        || (host.len() > ".bing.com".len()
            && host.as_bytes()[host.len() - ".bing.com".len()..].eq_ignore_ascii_case(b".bing.com"))
}

/// Return whether `url` points at a loopback host (`localhost`, `127.0.0.0/8`, `::1`).
///
/// Uses full RFC 3986 parsing via `reqwest::Url` so userinfo-spoofing URLs such as
/// `http://127.0.0.1:8080@evil.com/v1` are strictly rejected.
pub(crate) fn is_localhost_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") || bare.eq_ignore_ascii_case("localhost.") {
        return true;
    }
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Construct a concrete [`TranslationProvider`] from runtime configuration.
pub fn build_provider(
    cfg: &ProviderConfig,
    network: &NetworkConfig,
) -> Result<Arc<dyn TranslationProvider>, EngineError> {
    let timeout_ms = cfg.timeout_ms.unwrap_or(network.timeout_ms);
    let proxy = network.proxy.as_deref();

    match cfg.r#type {
        ProviderType::Google2 => {
            let base = resolve_endpoint(cfg, google2::DEFAULT_BASE_URL);
            let api_key = resolve_optional_api_key(cfg);
            let provider =
                google2::Google2Provider::new(cfg.id.clone(), &base, api_key, proxy, timeout_ms)?;
            Ok(Arc::new(provider))
        }
        ProviderType::Google => {
            let base = resolve_endpoint(cfg, google::DEFAULT_BASE_URL);
            let provider = google::GoogleProvider::new(cfg.id.clone(), &base, proxy, timeout_ms)?;
            Ok(Arc::new(provider))
        }
        ProviderType::Bing => {
            let provider = match resolve_optional_endpoint(cfg) {
                Some(base) => {
                    if is_bing_web_host(&base) {
                        bing::BingProvider::with_web_url(
                            cfg.id.clone(),
                            append_path_segment(&base, "/translator"),
                            proxy,
                            timeout_ms,
                        )?
                    } else {
                        bing::BingProvider::with_urls(
                            cfg.id.clone(),
                            append_path_segment(&base, "/translate/auth"),
                            append_path_segment(&base, "/translate"),
                            proxy,
                            timeout_ms,
                        )?
                    }
                }
                None => bing::BingProvider::new(cfg.id.clone(), proxy, timeout_ms)?,
            };
            Ok(Arc::new(provider))
        }
        ProviderType::OpenaiCompatible => {
            let provider = openai::OpenAiProvider::from_config(cfg, proxy, timeout_ms)?;
            Ok(Arc::new(provider))
        }
    }
}

/// Compute a deterministic fingerprint of connection/auth/timeout fields for config-update
/// diffing and cache key isolation.
///
/// If this fingerprint changes across `update_config`, the engine rebuilds the provider
/// client and resets its circuit breaker.
pub fn provider_config_fingerprint(cfg: &ProviderConfig, network: &NetworkConfig) -> String {
    let mut hasher = blake3::Hasher::new();
    let type_tag = match cfg.r#type {
        ProviderType::Google2 => "google2",
        ProviderType::Google => "google",
        ProviderType::Bing => "bing",
        ProviderType::OpenaiCompatible => "openaiCompatible",
    };
    let mirror = cfg
        .mirror
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_base_url)
        .unwrap_or_default();
    let base_url = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_base_url)
        .unwrap_or_default();
    let model = cfg.model.as_deref().map(str::trim).unwrap_or_default();
    let api_key = cfg.api_key.as_deref().map(str::trim).unwrap_or_default();
    let api_key_env = cfg
        .api_key_env
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    let proxy = network.proxy.as_deref().map(str::trim).unwrap_or_default();
    let timeout_ms = cfg.timeout_ms.unwrap_or(network.timeout_ms);

    update_len_prefixed(&mut hasher, type_tag.as_bytes());
    update_len_prefixed(&mut hasher, mirror.as_bytes());
    update_len_prefixed(&mut hasher, base_url.as_bytes());
    update_len_prefixed(&mut hasher, model.as_bytes());
    update_len_prefixed(&mut hasher, api_key.as_bytes());
    update_len_prefixed(&mut hasher, api_key_env.as_bytes());
    update_len_prefixed(&mut hasher, proxy.as_bytes());
    hasher.update(&timeout_ms.to_le_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Encode a single `application/x-www-form-urlencoded` component into `out`.
pub(crate) fn push_form_component(out: &mut String, input: &str) {
    use std::fmt::Write as _;
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(char::from(b));
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
}

/// Resolve optional API key from `cfg.api_key` or the environment variable in `cfg.api_key_env`.
pub(crate) fn resolve_optional_api_key(cfg: &ProviderConfig) -> Option<String> {
    if let Some(key) = cfg
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(key.to_owned());
    }
    if let Some(env_name) = cfg
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(val) = std::env::var(env_name)
    {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Resolve optional base URL preference (`base_url` -> `mirror`), trimming and filtering
/// whitespace-only entries before falling back.
pub(crate) fn resolve_optional_endpoint(cfg: &ProviderConfig) -> Option<String> {
    cfg.base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.mirror
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(normalize_base_url)
}

/// Resolve base URL preference: `base_url` -> `mirror` -> `default`.
pub(crate) fn resolve_endpoint(cfg: &ProviderConfig, default: &str) -> String {
    resolve_optional_endpoint(cfg).unwrap_or_else(|| default.to_owned())
}

/// Normalize a base URL or bare mirror hostname, ensuring a scheme and removing trailing `/`.
pub(crate) fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let has_http = trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"));
    let has_https = trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if has_http || has_https {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    }
}

/// Append `segment` (e.g. `"/chat/completions"` or `"/translator"`) to `base` without
/// duplicating it if already present, while preserving any query string (`?...`).
pub(crate) fn append_path_segment(base: &str, segment: &str) -> String {
    let (path_part, query_part) = match base.split_once('?') {
        Some((p, q)) => (p.trim_end_matches('/'), Some(q)),
        None => (base.trim_end_matches('/'), None),
    };
    let already_has = path_part.len() >= segment.len()
        && path_part.as_bytes()[path_part.len() - segment.len()..]
            .eq_ignore_ascii_case(segment.as_bytes());
    let mut out = String::with_capacity(
        path_part.len() + segment.len() + query_part.map_or(0, |q| q.len() + 1),
    );
    out.push_str(path_part);
    if !already_has {
        out.push_str(segment);
    }
    if let Some(q) = query_part {
        out.push('?');
        out.push_str(q);
    }
    out
}

/// Return whether `haystack` contains `lower_needle` (which must be lowercase ASCII)
/// using ASCII case-insensitive comparison without heap allocation.
pub(crate) fn contains_ascii_ci(haystack: &str, lower_needle: &[u8]) -> bool {
    find_ascii_ci(haystack, lower_needle).is_some()
}

/// Return the starting byte index of `lower_needle` (lowercase ASCII) in `haystack`,
/// matched ASCII case-insensitively without heap allocation.
pub(crate) fn find_ascii_ci(haystack: &str, lower_needle: &[u8]) -> Option<usize> {
    if lower_needle.is_empty() {
        return Some(0);
    }
    let hay = haystack.as_bytes();
    hay.windows(lower_needle.len()).position(|window| {
        window
            .iter()
            .zip(lower_needle)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

struct ResponseMeta {
    status: StatusCode,
    is_json: bool,
    retry_after: Option<Duration>,
}

fn extract_response_meta(response: &reqwest::Response) -> ResponseMeta {
    let status = response.status();
    let headers = response.headers();
    let is_json = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            contains_ascii_ci(ct, b"application/json") || contains_ascii_ci(ct, b"+json")
        });
    let retry_after = (status == StatusCode::TOO_MANY_REQUESTS)
        .then(|| {
            headers
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after)
        })
        .flatten();
    ResponseMeta {
        status,
        is_json,
        retry_after,
    }
}

#[derive(Clone, Copy)]
enum HtmlCaptchaCheck {
    OnSuccessAndError,
    OnErrorOnly,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureUrl {
    Yes,
    No,
}

async fn send_checked_response(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    captcha_check: HtmlCaptchaCheck,
    capture_url: CaptureUrl,
) -> Result<(Option<reqwest::Url>, String), EngineError> {
    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(EngineError::Cancelled),
        res = req.send() => res.map_err(map_reqwest_error)?,
    };
    let meta = extract_response_meta(&response);
    let final_url = (capture_url == CaptureUrl::Yes).then(|| response.url().clone());
    let body = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(EngineError::Cancelled),
        res = response.text() => res.map_err(map_reqwest_error)?,
    };
    let body = check_response(&meta, body, captcha_check)?;
    Ok((final_url, body))
}

/// Send an HTTP request, read its body cancellably, classify non-2xx statuses,
/// and detect HTTP 200 CAPTCHA challenge pages (without cloning headers or URL).
pub(crate) async fn send_checked_text(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let (_, body) = send_checked_response(
        req,
        cancel,
        HtmlCaptchaCheck::OnSuccessAndError,
        CaptureUrl::No,
    )
    .await?;
    Ok(body)
}

/// Variant of [`send_checked_text`] that also returns the final post-redirect URL
/// and defers HTTP 200 HTML CAPTCHA detection to the caller (used by Bing Web Translator
/// auth so legitimate `/translator` pages containing `"ShowCaptcha"` JS still parse tokens).
pub(crate) async fn send_checked_text_with_url(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(reqwest::Url, String), EngineError> {
    let (url, body) =
        send_checked_response(req, cancel, HtmlCaptchaCheck::OnErrorOnly, CaptureUrl::Yes).await?;
    let url = url.ok_or_else(|| {
        EngineError::InvalidResponse("missing post-redirect URL on HTTP response".to_owned())
    })?;
    Ok((url, body))
}

/// Normalize `source_lang`, defaulting blank or ASCII case-insensitive `"auto"` to `"auto"`.
pub(crate) fn normalize_source_lang(source_lang: &str) -> &str {
    let trimmed = source_lang.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        "auto"
    } else {
        trimmed
    }
}

/// Reject empty or whitespace-only translations returned for non-blank inputs.
pub(crate) fn ensure_non_empty_translations(
    provider: &str,
    items: &[&str],
    results: Vec<String>,
) -> Result<Vec<String>, EngineError> {
    if items
        .iter()
        .zip(&results)
        .any(|(src, dst)| !src.trim().is_empty() && dst.trim().is_empty())
    {
        return Err(EngineError::InvalidResponse(format!(
            "{provider} returned empty translation for non-empty input"
        )));
    }
    Ok(results)
}

fn check_response(
    meta: &ResponseMeta,
    body: String,
    captcha_check: HtmlCaptchaCheck,
) -> Result<String, EngineError> {
    if !meta.status.is_success() {
        return Err(classify_http_error(meta, &body));
    }
    if matches!(captcha_check, HtmlCaptchaCheck::OnSuccessAndError)
        && !meta.is_json
        && detect_captcha_html(&body)
    {
        return Err(EngineError::CaptchaDetected);
    }
    Ok(body)
}

/// Detect Google/Bing CAPTCHA or unusual-traffic challenge HTML pages, even on HTTP 200.
///
/// Bodies starting with `{` or `[` are treated as JSON payloads and never trigger HTML heuristics.
pub fn detect_captcha_html(body: &str) -> bool {
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return false;
    }

    let looks_like_html = contains_ascii_ci(trimmed, b"<html")
        || contains_ascii_ci(trimmed, b"<!doctype")
        || contains_ascii_ci(trimmed, b"<form")
        || contains_ascii_ci(trimmed, b"<title")
        || contains_ascii_ci(trimmed, b"<div");

    if !looks_like_html {
        return contains_ascii_ci(trimmed, b"google.com/sorry")
            || contains_ascii_ci(trimmed, b"/sorry/index");
    }

    contains_ascii_ci(trimmed, b"/sorry/")
        || contains_ascii_ci(trimmed, b"unusual traffic")
        || contains_ascii_ci(trimmed, b"captcha")
        || contains_ascii_ci(trimmed, b"our systems have detected")
}

/// Classify a non-success HTTP response into the appropriate [`EngineError`].
///
/// Checks `429 Too Many Requests` before HTML CAPTCHA heuristics so `Retry-After` is never
/// discarded when a 429 body also contains an HTML challenge page.
fn classify_http_error(meta: &ResponseMeta, body: &str) -> EngineError {
    if meta.status == StatusCode::TOO_MANY_REQUESTS {
        return EngineError::RateLimited429 {
            retry_after: meta.retry_after,
        };
    }
    if !meta.is_json && detect_captcha_html(body) {
        return EngineError::CaptchaDetected;
    }
    match meta.status {
        StatusCode::FORBIDDEN => EngineError::QuotaForbidden403,
        StatusCode::UNAUTHORIZED => EngineError::Unauthorized401,
        other => EngineError::HttpStatus {
            status: other.as_u16(),
            body: truncate_body(body),
        },
    }
}

pub(crate) fn map_reqwest_error(mut err: reqwest::Error) -> EngineError {
    if err.is_timeout() {
        return EngineError::Timeout;
    }
    if let Some(url) = err.url_mut() {
        url.set_query(None);
        let _ = url.set_password(None);
    }
    EngineError::Network(err.to_string())
}

pub(crate) fn truncate_body(body: &str) -> String {
    let mut chars = body.chars();
    let truncated: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::{
        append_path_segment, normalize_source_lang, push_form_component, resolve_optional_endpoint,
        truncate_body,
    };
    use rstrans_protocol::config::ProviderConfig;

    #[test]
    fn normalize_source_lang_handles_blank_and_case_insensitive_auto() {
        for raw in ["", "   ", "auto", "AUTO", "  Auto  "] {
            assert_eq!(
                normalize_source_lang(raw),
                "auto",
                "expected {raw:?} to normalize to \"auto\""
            );
        }
        assert_eq!(
            normalize_source_lang("  en-US  "),
            "en-US",
            "explicit non-auto language tag should only be trimmed"
        );
    }

    #[test]
    fn push_form_component_appends_and_encodes_utf8_and_spaces() {
        let mut buf = String::from("q=");
        push_form_component(&mut buf, "hello world & 你好_1.0~");
        assert_eq!(
            buf, "q=hello+world+%26+%E4%BD%A0%E5%A5%BD_1.0%7E",
            "form encoding should encode spaces as + and UTF-8 bytes as percent-hex"
        );
    }

    #[test]
    fn truncate_body_preserves_short_text_and_handles_multibyte_boundaries() {
        assert_eq!(truncate_body("ok"), "ok", "short body stays unchanged");
        let long_cjk = "测".repeat(400);
        let truncated = truncate_body(&long_cjk);
        assert!(
            truncated.ends_with("..."),
            "long body should end with ellipsis"
        );
        assert!(
            truncated.chars().count() < long_cjk.chars().count(),
            "long CJK body must be truncated by scalar count"
        );
    }

    #[test]
    fn resolve_optional_endpoint_falls_back_past_whitespace_base_url() {
        let cfg = ProviderConfig {
            id: "test".to_owned(),
            r#type: rstrans_protocol::config::ProviderType::Google,
            enabled: true,
            mirror: Some("mirror.example.com".to_owned()),
            base_url: Some("   ".to_owned()),
            model: None,
            api_key_env: None,
            api_key: None,
            rate_limit: None,
            batch: None,
            timeout_ms: None,
        };
        assert_eq!(
            resolve_optional_endpoint(&cfg).as_deref(),
            Some("https://mirror.example.com"),
            "whitespace-only base_url must fall back to mirror"
        );
    }

    #[test]
    fn append_path_segment_deduplicates_and_preserves_query() {
        assert_eq!(
            append_path_segment("https://www.bing.com/translator", "/translator"),
            "https://www.bing.com/translator",
            "should not double-append /translator"
        );
        assert_eq!(
            append_path_segment(
                "https://api.example.com/v1?api-version=2024",
                "/chat/completions"
            ),
            "https://api.example.com/v1/chat/completions?api-version=2024",
            "should preserve query string when appending path segment"
        );
        assert_eq!(
            append_path_segment(
                "https://api.example.com/v1/chat/completions?api-version=2024",
                "/chat/completions"
            ),
            "https://api.example.com/v1/chat/completions?api-version=2024",
            "should not duplicate /chat/completions when query string is present"
        );
    }
}
