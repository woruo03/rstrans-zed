//! Translation provider trait, shared HTTP client builder, and CAPTCHA/status classification.

pub mod bing;
pub mod google;
pub mod google2;
pub mod openai;

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::{Client, StatusCode};
use rstrans_protocol::config::{
    BatchConfig, NetworkConfig, ProviderConfig, ProviderType, RateLimitConfig,
};
use tokio_util::sync::CancellationToken;

use crate::circuit::parse_retry_after;
use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::store::update_len_prefixed;

/// Boxed `Send` future returned by [`TranslationProvider::translate_batch`].
pub type ProviderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const MAX_ERROR_BODY_CHARS: usize = 300;
pub(crate) const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Mode controlling provider prompt behavior (primarily for LLM providers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TranslateMode {
    /// Standard code comment, documentation, or prose translation.
    #[default]
    Standard,
    /// Concise English phrase translation optimized for identifier naming.
    VarName,
}

impl TranslateMode {
    /// Return the stable lowercase wire/cache tag for this mode (`"standard"` or `"varname"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::VarName => "varname",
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
        items: &'a [String],
        source_lang: &'a str,
        target_lang: &'a str,
        glossary_prompt: Option<&'a str>,
        mode: TranslateMode,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a, Result<Vec<String>, EngineError>>;
}

/// Build a `reqwest::Client` using `rustls`, optional HTTP/HTTPS/SOCKS5 proxy, and timeout.
pub fn build_http_client(proxy: Option<&str>, timeout_ms: u64) -> Result<Client, EngineError> {
    build_http_client_inner(proxy, timeout_ms, ProxyPolicy::SystemDefault)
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

    if let Some(proxy_url) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let reqwest_proxy = reqwest::Proxy::all(proxy_url)
            .map_err(|err| EngineError::Config(format!("invalid proxy URL: {err}")))?;
        builder = builder.proxy(reqwest_proxy);
    } else if matches!(policy, ProxyPolicy::BypassForLocalhost) {
        builder = builder.no_proxy();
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
            let provider = match cfg
                .base_url
                .as_deref()
                .or(cfg.mirror.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => {
                    let base = normalize_base_url(raw);
                    if is_bing_web_host(&base) {
                        bing::BingProvider::with_web_url(
                            cfg.id.clone(),
                            format!("{base}/translator"),
                            proxy,
                            timeout_ms,
                        )?
                    } else {
                        bing::BingProvider::with_urls(
                            cfg.id.clone(),
                            format!("{base}/translate/auth"),
                            format!("{base}/translate"),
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

/// Resolve base URL preference: `base_url` -> `mirror` -> `default`.
pub(crate) fn resolve_endpoint(cfg: &ProviderConfig, default: &str) -> String {
    cfg.base_url
        .as_deref()
        .or(cfg.mirror.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| default.to_owned(), normalize_base_url)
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

/// Return whether `haystack` contains `lower_needle` (which must be lowercase ASCII)
/// using ASCII case-insensitive comparison without heap allocation.
fn contains_ascii_ci(haystack: &str, lower_needle: &[u8]) -> bool {
    if lower_needle.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    hay.windows(lower_needle.len()).any(|window| {
        window
            .iter()
            .zip(lower_needle)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

/// Send an HTTP request and read its text body while honoring `cancel`.
pub(crate) async fn send_cancellable_text(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<(StatusCode, HeaderMap, reqwest::Url, String), EngineError> {
    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(EngineError::Cancelled),
        res = req.send() => res.map_err(|err| map_reqwest_error(&err))?,
    };

    let status = response.status();
    let headers = response.headers().clone();
    let final_url = response.url().clone();
    let body = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(EngineError::Cancelled),
        res = response.text() => res.map_err(|err| map_reqwest_error(&err))?,
    };

    Ok((status, headers, final_url, body))
}

/// Send an HTTP request, read its body cancellably, classify non-2xx statuses,
/// and detect HTTP 200 CAPTCHA challenge pages.
pub(crate) async fn send_checked_text(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let (status, headers, _url, body) = send_cancellable_text(req, cancel).await?;
    if !status.is_success() {
        return Err(classify_http_error(status, &headers, &body));
    }
    if is_captcha_response(&headers, &body) {
        return Err(EngineError::CaptchaDetected);
    }
    Ok(body)
}

/// Check whether an HTTP response is a CAPTCHA/unusual-traffic challenge page.
///
/// Returns `false` when the `Content-Type` header indicates JSON (preventing legitimate
/// translated text mentioning `<div>` and `captcha` from falsely tripping the circuit breaker).
pub(crate) fn is_captcha_response(headers: &HeaderMap, body: &str) -> bool {
    let is_json = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            contains_ascii_ci(ct, b"application/json") || contains_ascii_ci(ct, b"+json")
        });
    if is_json {
        return false;
    }
    detect_captcha_html(body)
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
        || contains_ascii_ci(trimmed, b"recaptcha")
        || contains_ascii_ci(trimmed, b"g-recaptcha")
        || contains_ascii_ci(trimmed, b"captcha-form")
        || contains_ascii_ci(trimmed, b"captcha")
        || contains_ascii_ci(trimmed, b"our systems have detected")
}

/// Classify a non-success HTTP response into the appropriate [`EngineError`].
pub(crate) fn classify_http_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> EngineError {
    if is_captcha_response(headers, body) {
        return EngineError::CaptchaDetected;
    }
    match status {
        StatusCode::TOO_MANY_REQUESTS => {
            let retry_after = headers
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);
            EngineError::RateLimited429 { retry_after }
        }
        StatusCode::FORBIDDEN => EngineError::QuotaForbidden403,
        StatusCode::UNAUTHORIZED => EngineError::Unauthorized401,
        other => EngineError::HttpStatus {
            status: other.as_u16(),
            body: truncate_body(body),
        },
    }
}

pub(crate) fn map_reqwest_error(err: &reqwest::Error) -> EngineError {
    if err.is_timeout() {
        EngineError::Timeout
    } else {
        EngineError::Network(err.to_string())
    }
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
    use super::{push_form_component, truncate_body};

    #[test]
    fn push_form_component_appends_and_encodes_utf8_and_spaces() {
        let mut buf = String::from("q=");
        push_form_component(&mut buf, "hello world & 你好_1.0~");
        assert_eq!(buf, "q=hello+world+%26+%E4%BD%A0%E5%A5%BD_1.0%7E");
    }

    #[test]
    fn truncate_body_preserves_short_text_and_handles_multibyte_boundaries() {
        assert_eq!(truncate_body("ok"), "ok");
        let long_cjk = "测".repeat(400);
        let truncated = truncate_body(&long_cjk);
        assert!(truncated.ends_with("..."));
        assert!(truncated.chars().count() < long_cjk.chars().count());
    }
}
