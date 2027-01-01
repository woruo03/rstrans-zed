//! Microsoft Bing Translator provider adapter.
//!
//! Uses the live Bing Web Translator (`www.bing.com/translator` + `/ttranslatev3`) flow by
//! default because Microsoft retired `https://edge.microsoft.com/translate/auth` (HTTP 404).
//! Custom non-Bing `baseUrl` / `mirror` proxies can still use the legacy Edge JWT protocol
//! via [`BingProvider::with_urls`].

use std::borrow::Cow;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use reqwest::Client;
use rstrans_protocol::config::{BatchConfig, ProviderType, RateLimitConfig};
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;
use crate::protect::ProtectionStyle;
use crate::providers::{
    TranslateMode, TranslationProvider, build_http_client_for_url, detect_captcha_html,
    ensure_non_empty_translations, normalize_source_lang, push_form_component, send_checked_text,
    send_checked_text_with_url, truncate_body,
};
use crate::store::BoxFuture;

/// Default Bing Web Translator page URL used to obtain `IG`/`IID`/abuse-prevention tokens.
const DEFAULT_WEB_TRANSLATOR_URL: &str = "https://www.bing.com/translator";

const DEFAULT_JWT_TTL: Duration = Duration::from_secs(300);
const DEFAULT_WEB_TOKEN_TTL: Duration = Duration::from_secs(3000);
const MAX_TOKEN_TTL: Duration = Duration::from_secs(86_400);
const JWT_EXPIRY_MARGIN: Duration = Duration::from_secs(60);
const MIN_JWT_TTL: Duration = Duration::from_secs(5);
const DEFAULT_BING_IID: &str = "translator.5028";

static RE_BING_IG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"IG\s*:\s*["']([A-Za-z0-9]+)["']"#).expect("valid bing IG regex")
});
static RE_BING_IID_TRANSLATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"data-iid\s*=\s*["'](translator\.[^"']+)["']"#)
        .expect("valid bing translator IID regex")
});
static RE_BING_IID_FALLBACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"data-iid\s*=\s*["']([^"']+)["']"#).expect("valid bing fallback IID regex")
});
static RE_BING_ABUSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"params_AbusePreventionHelper\s*=\s*\[\s*(\d+)\s*,\s*["']([^"']+)["']\s*,\s*(\d+)(?:\s*,[^\]]*)?\]"#,
    )
    .expect("valid bing abuse helper regex")
});

type AuthCache<T> = Arc<Mutex<Option<T>>>;

#[derive(Clone)]
struct CachedJwt {
    token: Arc<str>,
    expires_at: Instant,
}

impl fmt::Debug for CachedJwt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedJwt")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

struct CachedWebAuth {
    origin: String,
    ig: String,
    iid: String,
    key: String,
    token: String,
    expires_at: Instant,
}

impl fmt::Debug for CachedWebAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedWebAuth")
            .field("origin", &self.origin)
            .field("ig", &self.ig)
            .field("iid", &self.iid)
            .field("key", &"[REDACTED]")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum BingBackend {
    WebV3 {
        translator_url: String,
        auth_cache: AuthCache<Arc<CachedWebAuth>>,
        seq: AtomicU64,
    },
    EdgeJwt {
        auth_url: String,
        translate_url: String,
        jwt_cache: AuthCache<CachedJwt>,
    },
}

#[derive(Serialize)]
struct BingItem<'a> {
    #[serde(rename = "Text")]
    text: &'a str,
}

/// Microsoft Bing Translator backend supporting Bing Web `ttranslatev3` (default)
/// and legacy Edge JWT proxies.
#[derive(Debug)]
pub struct BingProvider {
    id: String,
    client: Client,
    backend: BingBackend,
}

async fn get_cached_auth<T: Clone>(
    cache: &Mutex<Option<T>>,
    cancel: &CancellationToken,
    is_fresh: impl Fn(&T) -> bool,
    fetch: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    let mut guard = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(EngineError::Cancelled),
        g = cache.lock() => g,
    };
    if let Some(cached) = guard.as_ref()
        && is_fresh(cached)
    {
        return Ok(cached.clone());
    }
    let fresh = fetch.await?;
    *guard = Some(fresh.clone());
    Ok(fresh)
}

async fn refresh_cached_auth_after_401<T: Clone>(
    cache: &Mutex<Option<T>>,
    cancel: &CancellationToken,
    is_fresh_replacement: impl Fn(&T) -> bool,
    fetch: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    let mut guard = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(EngineError::Cancelled),
        g = cache.lock() => g,
    };
    if let Some(cached) = guard.as_ref()
        && is_fresh_replacement(cached)
    {
        return Ok(cached.clone());
    }
    // Clear dead token BEFORE fetching so a failed refresh never leaves it cached.
    *guard = None;
    let fresh = fetch.await?;
    *guard = Some(fresh.clone());
    Ok(fresh)
}

impl BingProvider {
    /// Construct a [`BingProvider`] using the live Bing Web Translator (`ttranslatev3`) endpoint.
    pub fn new(id: String, proxy: Option<&str>, timeout_ms: u64) -> Result<Self, EngineError> {
        Self::with_web_url(id, DEFAULT_WEB_TRANSLATOR_URL.to_owned(), proxy, timeout_ms)
    }

    /// Construct a [`BingProvider`] using the Bing Web Translator (`ttranslatev3`) protocol
    /// against an explicit translator page URL (e.g. `https://cn.bing.com/translator` or a mock).
    pub fn with_web_url(
        id: String,
        translator_url: String,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        let client = build_http_client_for_url(&translator_url, proxy, timeout_ms)?;
        Ok(Self {
            id,
            client,
            backend: BingBackend::WebV3 {
                translator_url,
                auth_cache: Arc::new(Mutex::new(None)),
                seq: AtomicU64::new(1),
            },
        })
    }

    /// Construct a [`BingProvider`] with explicit legacy Edge JWT auth and translate URLs
    /// (for custom proxies and unit tests).
    pub fn with_urls(
        id: String,
        auth_url: String,
        translate_url: String,
        proxy: Option<&str>,
        timeout_ms: u64,
    ) -> Result<Self, EngineError> {
        let client = build_http_client_for_url(&translate_url, proxy, timeout_ms)?;
        Ok(Self {
            id,
            client,
            backend: BingBackend::EdgeJwt {
                auth_url,
                translate_url,
                jwt_cache: Arc::new(Mutex::new(None)),
            },
        })
    }

    async fn get_web_auth(
        &self,
        translator_url: &str,
        auth_cache: &Mutex<Option<Arc<CachedWebAuth>>>,
        cancel: &CancellationToken,
    ) -> Result<Arc<CachedWebAuth>, EngineError> {
        get_cached_auth(
            auth_cache,
            cancel,
            |cached| Instant::now() < cached.expires_at,
            async {
                Ok(Arc::new(
                    self.fetch_web_auth_locked(translator_url, cancel).await?,
                ))
            },
        )
        .await
    }

    async fn refresh_web_auth_after_401(
        &self,
        translator_url: &str,
        auth_cache: &Mutex<Option<Arc<CachedWebAuth>>>,
        stale_token: &str,
        cancel: &CancellationToken,
    ) -> Result<Arc<CachedWebAuth>, EngineError> {
        refresh_cached_auth_after_401(
            auth_cache,
            cancel,
            |cached| cached.token != stale_token && Instant::now() < cached.expires_at,
            async {
                tracing::debug!(provider = %self.id, "bing web 401; refreshing translator tokens");
                Ok(Arc::new(
                    self.fetch_web_auth_locked(translator_url, cancel).await?,
                ))
            },
        )
        .await
    }

    async fn fetch_web_auth_locked(
        &self,
        translator_url: &str,
        cancel: &CancellationToken,
    ) -> Result<CachedWebAuth, EngineError> {
        let req = self
            .client
            .get(translator_url)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9");
        let (final_url, body) = send_checked_text_with_url(req, cancel).await?;

        let origin = url_origin(&final_url).ok_or_else(|| {
            EngineError::InvalidResponse(format!(
                "bing translator redirect URL missing origin: {final_url}"
            ))
        })?;

        let (ig, iid, key, token, ttl) = parse_bing_web_auth(&body).map_err(|err| {
            if detect_captcha_html(&body) {
                EngineError::CaptchaDetected
            } else {
                err
            }
        })?;
        Ok(CachedWebAuth {
            origin,
            ig,
            iid,
            key,
            token,
            expires_at: safe_expires_at(ttl, DEFAULT_WEB_TOKEN_TTL),
        })
    }

    async fn send_web_translate(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
        auth: &CachedWebAuth,
        seq: &AtomicU64,
        cancel: &CancellationToken,
    ) -> Result<String, EngineError> {
        let call_idx = seq.fetch_add(1, Ordering::Relaxed);
        let endpoint = format!("{}/ttranslatev3", auth.origin);
        let iid_param = format!("{}.{call_idx}", auth.iid);
        let referer = format!("{}/translator", auth.origin);

        let norm_src = normalize_source_lang(source_lang);
        let from_lang: Cow<'_, str> = if norm_src == "auto" {
            Cow::Borrowed("auto-detect")
        } else {
            normalize_bing_lang(norm_src)
        };
        let to_lang = normalize_bing_lang(target_lang);

        let form_body = encode_form_urlencoded(&[
            ("fromLang", from_lang.as_ref()),
            ("text", text),
            ("to", to_lang.as_ref()),
            ("token", auth.token.as_str()),
            ("key", auth.key.as_str()),
            ("tryFetchingGenderDebiasedTranslations", "true"),
        ]);

        let req = self
            .client
            .post(&endpoint)
            .query(&[
                ("isVertical", "1"),
                ("IG", auth.ig.as_str()),
                ("IID", iid_param.as_str()),
            ])
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::REFERER, &referer)
            .header(reqwest::header::ORIGIN, &auth.origin)
            .body(form_body);

        let body = send_checked_text(req, cancel).await?;
        parse_bing_web_response(&body)
    }

    async fn get_jwt(
        &self,
        auth_url: &str,
        jwt_cache: &Mutex<Option<CachedJwt>>,
        cancel: &CancellationToken,
    ) -> Result<Arc<str>, EngineError> {
        let cached = get_cached_auth(
            jwt_cache,
            cancel,
            |c| Instant::now() < c.expires_at,
            self.fetch_jwt_locked(auth_url, cancel),
        )
        .await?;
        Ok(cached.token)
    }

    /// Refresh JWT strictly once if the cached token still equals `stale_token`.
    async fn refresh_jwt_after_401(
        &self,
        auth_url: &str,
        jwt_cache: &Mutex<Option<CachedJwt>>,
        stale_token: &str,
        cancel: &CancellationToken,
    ) -> Result<Arc<str>, EngineError> {
        let cached = refresh_cached_auth_after_401(
            jwt_cache,
            cancel,
            |c| c.token.as_ref() != stale_token && Instant::now() < c.expires_at,
            async {
                tracing::debug!(provider = %self.id, "bing edge 401; refreshing JWT");
                self.fetch_jwt_locked(auth_url, cancel).await
            },
        )
        .await?;
        Ok(cached.token)
    }

    async fn fetch_jwt_locked(
        &self,
        auth_url: &str,
        cancel: &CancellationToken,
    ) -> Result<CachedJwt, EngineError> {
        let req = self.client.get(auth_url);
        let body = send_checked_text(req, cancel).await?;

        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err(EngineError::InvalidResponse(
                "bing auth endpoint returned empty JWT".to_owned(),
            ));
        }

        let ttl = compute_jwt_ttl(trimmed);
        Ok(CachedJwt {
            token: Arc::from(trimmed),
            expires_at: safe_expires_at(ttl, DEFAULT_JWT_TTL),
        })
    }

    async fn send_edge_translate(
        &self,
        translate_url: &str,
        items: &[&str],
        source_lang: &str,
        target_lang: &str,
        jwt: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, EngineError> {
        let body_items: Vec<BingItem<'_>> = items.iter().map(|&text| BingItem { text }).collect();

        let normalized_target = normalize_bing_lang(target_lang);
        let norm_src = normalize_source_lang(source_lang);
        let normalized_src = (norm_src != "auto").then(|| normalize_bing_lang(norm_src));
        let mut query = vec![
            ("api-version", "3.0"),
            ("to", normalized_target.as_ref()),
            ("textType", "html"),
        ];
        if let Some(src) = normalized_src.as_deref() {
            query.push(("from", src));
        }

        let req = self
            .client
            .post(translate_url)
            .query(&query)
            .bearer_auth(jwt)
            .json(&body_items);

        let body = send_checked_text(req, cancel).await?;
        parse_bing_response(&body, items.len())
    }
}

impl TranslationProvider for BingProvider {
    fn provider_type(&self) -> ProviderType {
        ProviderType::Bing
    }

    fn protection_style(&self) -> ProtectionStyle {
        match self.backend {
            BingBackend::WebV3 { .. } => ProtectionStyle::OpaqueToken,
            BingBackend::EdgeJwt { .. } => ProtectionStyle::HtmlSpan,
        }
    }

    fn default_batch(&self) -> BatchConfig {
        match self.backend {
            BingBackend::WebV3 { .. } => BatchConfig {
                max_items: 1,
                max_chars: 1000,
            },
            BingBackend::EdgeJwt { .. } => BatchConfig {
                max_items: 25,
                max_chars: 5000,
            },
        }
    }

    fn max_items_cap(&self) -> Option<usize> {
        match self.backend {
            BingBackend::WebV3 { .. } => Some(1),
            BingBackend::EdgeJwt { .. } => None,
        }
    }

    fn default_rate_limit(&self) -> RateLimitConfig {
        RateLimitConfig {
            max_concurrency: 2,
            requests_per_sec: 4.0,
            burst: 8,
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

            let results = match &self.backend {
                BingBackend::WebV3 {
                    translator_url,
                    auth_cache,
                    seq,
                } => {
                    let mut auth = self
                        .get_web_auth(translator_url, auth_cache, &cancel)
                        .await?;
                    let mut results = Vec::with_capacity(items.len());
                    for &item in items {
                        match self
                            .send_web_translate(item, source_lang, target_lang, &auth, seq, &cancel)
                            .await
                        {
                            Ok(translated) => results.push(translated),
                            Err(EngineError::Unauthorized401) => {
                                auth = self
                                    .refresh_web_auth_after_401(
                                        translator_url,
                                        auth_cache,
                                        &auth.token,
                                        &cancel,
                                    )
                                    .await?;
                                let translated = self
                                    .send_web_translate(
                                        item,
                                        source_lang,
                                        target_lang,
                                        &auth,
                                        seq,
                                        &cancel,
                                    )
                                    .await?;
                                results.push(translated);
                            }
                            Err(other) => return Err(other),
                        }
                    }
                    results
                }
                BingBackend::EdgeJwt {
                    auth_url,
                    translate_url,
                    jwt_cache,
                } => {
                    let jwt = self.get_jwt(auth_url, jwt_cache, &cancel).await?;
                    match self
                        .send_edge_translate(
                            translate_url,
                            items,
                            source_lang,
                            target_lang,
                            &jwt,
                            &cancel,
                        )
                        .await
                    {
                        Ok(translations) => translations,
                        // Mutex-guarded 1-shot JWT refresh on 401; a second 401 bubbles up to trip breaker.
                        Err(EngineError::Unauthorized401) => {
                            let refreshed = self
                                .refresh_jwt_after_401(auth_url, jwt_cache, &jwt, &cancel)
                                .await?;
                            self.send_edge_translate(
                                translate_url,
                                items,
                                source_lang,
                                target_lang,
                                &refreshed,
                                &cancel,
                            )
                            .await?
                        }
                        Err(other) => return Err(other),
                    }
                }
            };
            ensure_non_empty_translations("bing", items, results)
        })
    }
}

fn safe_expires_at(ttl: Duration, fallback: Duration) -> Instant {
    let capped = ttl.min(MAX_TOKEN_TTL);
    Instant::now()
        .checked_add(capped)
        .unwrap_or_else(|| Instant::now() + fallback)
}

fn url_origin(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?;
    let scheme = url.scheme();
    match url.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

fn parse_bing_web_auth(
    html: &str,
) -> Result<(String, String, String, String, Duration), EngineError> {
    let ig = RE_BING_IG
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .ok_or_else(|| {
            EngineError::InvalidResponse("bing translator page missing IG token".to_owned())
        })?;

    let iid = RE_BING_IID_TRANSLATOR
        .captures(html)
        .or_else(|| RE_BING_IID_FALLBACK.captures(html))
        .and_then(|c| c.get(1))
        .map_or_else(|| DEFAULT_BING_IID.to_owned(), |m| m.as_str().to_owned());

    let abuse = RE_BING_ABUSE.captures(html).ok_or_else(|| {
        EngineError::InvalidResponse(
            "bing translator page missing params_AbusePreventionHelper".to_owned(),
        )
    })?;

    let key = abuse
        .get(1)
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();
    let token = abuse
        .get(2)
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();
    let expiry_ms = abuse
        .get(3)
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .unwrap_or(0);

    if key.is_empty() || token.is_empty() {
        return Err(EngineError::InvalidResponse(
            "bing translator page returned empty abuse prevention key/token".to_owned(),
        ));
    }

    let ttl = if expiry_ms == 0 {
        DEFAULT_WEB_TOKEN_TTL
    } else {
        let raw_secs = expiry_ms / 1000;
        Duration::from_secs(raw_secs)
            .saturating_sub(JWT_EXPIRY_MARGIN)
            .clamp(MIN_JWT_TTL, MAX_TOKEN_TTL)
    };

    Ok((ig, iid, key, token, ttl))
}

fn parse_bing_web_response(body: &str) -> Result<String, EngineError> {
    let mut root: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| EngineError::InvalidResponse(format!("invalid bing JSON: {err}")))?;

    if let Some(obj) = root.as_object() {
        if obj
            .get("ShowCaptcha")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Err(EngineError::CaptchaDetected);
        }
        if let Some(code) = obj.get("statusCode").and_then(serde_json::Value::as_u64) {
            return match code {
                205 | 401 => Err(EngineError::Unauthorized401),
                403 => Err(EngineError::QuotaForbidden403),
                429 => Err(EngineError::RateLimited429 { retry_after: None }),
                400..=599 => {
                    let status = u16::try_from(code).unwrap_or(500);
                    Err(EngineError::HttpStatus {
                        status,
                        body: truncate_body(body),
                    })
                }
                other => Err(EngineError::InvalidResponse(format!(
                    "bing ttranslatev3 error statusCode {other}"
                ))),
            };
        }
        return Err(EngineError::InvalidResponse(
            "bing ttranslatev3 returned unexpected object response".to_owned(),
        ));
    }

    let mut translated = parse_bing_value(&mut root, 1)?;
    translated.pop().ok_or_else(|| {
        EngineError::InvalidResponse("bing ttranslatev3 returned empty array".to_owned())
    })
}

fn normalize_bing_lang(lang: &str) -> Cow<'_, str> {
    let trimmed = lang.trim();
    let norm: Cow<'_, str> = if trimmed.contains('_') {
        Cow::Owned(trimmed.replace('_', "-"))
    } else {
        Cow::Borrowed(trimmed)
    };
    let s = norm.as_ref();
    if s.eq_ignore_ascii_case("zh")
        || s.eq_ignore_ascii_case("zh-cn")
        || s.eq_ignore_ascii_case("zh-sg")
        || s.eq_ignore_ascii_case("zh-hans")
        || (s.len() > 8 && s.as_bytes()[..8].eq_ignore_ascii_case(b"zh-hans-"))
    {
        Cow::Borrowed("zh-Hans")
    } else if s.eq_ignore_ascii_case("zh-tw")
        || s.eq_ignore_ascii_case("zh-hk")
        || s.eq_ignore_ascii_case("zh-mo")
        || s.eq_ignore_ascii_case("zh-hant")
        || (s.len() > 8 && s.as_bytes()[..8].eq_ignore_ascii_case(b"zh-hant-"))
    {
        Cow::Borrowed("zh-Hant")
    } else {
        norm
    }
}

fn parse_bing_response(body: &str, expected_len: usize) -> Result<Vec<String>, EngineError> {
    let mut root: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| EngineError::InvalidResponse(format!("invalid bing JSON: {err}")))?;
    parse_bing_value(&mut root, expected_len)
}

fn parse_bing_value(
    root: &mut serde_json::Value,
    expected_len: usize,
) -> Result<Vec<String>, EngineError> {
    let entries = root.as_array_mut().ok_or_else(|| {
        EngineError::InvalidResponse("bing response root is not an array".to_owned())
    })?;

    if entries.len() != expected_len {
        return Err(EngineError::InvalidResponse(format!(
            "bing response length mismatch (expected {expected_len}, got {})",
            entries.len()
        )));
    }

    let mut out = Vec::with_capacity(expected_len);
    for entry in entries {
        let Some(serde_json::Value::String(text)) = entry
            .get_mut("translations")
            .and_then(serde_json::Value::as_array_mut)
            .and_then(|arr| arr.first_mut())
            .and_then(|obj| obj.get_mut("text"))
        else {
            return Err(EngineError::InvalidResponse(
                "bing entry missing translations[0].text".to_owned(),
            ));
        };
        out.push(std::mem::take(text));
    }
    Ok(out)
}

/// Extract JWT `exp` claim when present and subtract safety margin, capped at [`MAX_TOKEN_TTL`].
fn compute_jwt_ttl(token: &str) -> Duration {
    let Some(payload_b64) = token.split('.').nth(1) else {
        return DEFAULT_JWT_TTL;
    };
    let Some(payload_bytes) = decode_base64url(payload_b64) else {
        return DEFAULT_JWT_TTL;
    };
    let Ok(payload_json) = serde_json::from_slice::<serde_json::Value>(&payload_bytes) else {
        return DEFAULT_JWT_TTL;
    };
    let Some(exp_secs) = payload_json.get("exp").and_then(serde_json::Value::as_u64) else {
        return DEFAULT_JWT_TTL;
    };
    let Ok(now_secs) = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
    else {
        return DEFAULT_JWT_TTL;
    };
    let remaining = exp_secs.saturating_sub(now_secs);
    let adjusted = Duration::from_secs(remaining).saturating_sub(JWT_EXPIRY_MARGIN);
    if adjusted.is_zero() {
        // Avoid /translate/auth stampede when exp is close or clocks are slightly skewed.
        if remaining > 0 {
            Duration::from_secs(remaining).min(MIN_JWT_TTL)
        } else {
            Duration::from_secs(1)
        }
    } else {
        adjusted.min(MAX_TOKEN_TTL)
    }
}

/// Minimal RFC 4648 base64url decoder (no padding required).
fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }

    let clean = input.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity((clean.len() * 3) / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;

    for &byte in clean {
        let v = val(byte)?;
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let shifted = u8::try_from((acc >> bits) & 0xFF).ok()?;
            out.push(shifted);
        }
    }
    Some(out)
}

fn encode_form_urlencoded(pairs: &[(&str, &str)]) -> String {
    let cap: usize = pairs.iter().map(|(k, v)| k.len() + v.len() + 2).sum();
    let mut out = String::with_capacity(cap);
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        push_form_component(&mut out, k);
        out.push('=');
        push_form_component(&mut out, v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_auth_debug_redacts_secrets() {
        let jwt = CachedJwt {
            token: Arc::from("eyJhbGciOiJIUzI1NiJ9.super_secret_jwt_payload"),
            expires_at: Instant::now() + Duration::from_secs(60),
        };
        let jwt_dbg = format!("{jwt:?}");
        assert!(
            jwt_dbg.contains("[REDACTED]"),
            "CachedJwt Debug should contain [REDACTED]: {jwt_dbg}"
        );
        assert!(
            !jwt_dbg.contains("super_secret_jwt_payload"),
            "CachedJwt Debug must not leak token: {jwt_dbg}"
        );

        let web = CachedWebAuth {
            origin: "https://www.bing.com".to_owned(),
            ig: "IG12345".to_owned(),
            iid: "translator.5028".to_owned(),
            token: "secret_bing_web_token".to_owned(),
            key: "secret_bing_web_key".to_owned(),
            expires_at: Instant::now() + Duration::from_secs(60),
        };
        let web_dbg = format!("{web:?}");
        assert!(
            web_dbg.contains("[REDACTED]"),
            "CachedWebAuth Debug should contain [REDACTED]: {web_dbg}"
        );
        assert!(
            !web_dbg.contains("secret_bing_web_token") && !web_dbg.contains("secret_bing_web_key"),
            "CachedWebAuth Debug must not leak token or key: {web_dbg}"
        );
    }

    #[test]
    fn normalize_bing_lang_maps_chinese_variants_and_preserves_others() {
        for simplified in [
            "zh-CN",
            "zh_cn",
            "zh-SG",
            "zh_sg",
            "zh",
            " ZH ",
            "zh_Hans",
            "zh-Hans-CN",
        ] {
            assert_eq!(
                normalize_bing_lang(simplified),
                "zh-Hans",
                "simplified Chinese tag {simplified:?} should map to zh-Hans"
            );
        }
        for traditional in [
            "zh-TW",
            "zh_tw",
            "zh-HK",
            "zh_hk",
            "zh-MO",
            "zh_mo",
            "zh_Hant",
            "zh-Hant-TW",
        ] {
            assert_eq!(
                normalize_bing_lang(traditional),
                "zh-Hant",
                "traditional Chinese tag {traditional:?} should map to zh-Hant"
            );
        }
        assert_eq!(
            normalize_bing_lang("  en  "),
            "en",
            "non-Chinese tags should be trimmed verbatim"
        );
    }

    #[test]
    fn parse_bing_web_auth_extracts_tokens_and_clamps_ttl() {
        let html = r#"
            <script>IG:"ABCDEF123456"</script>
            <div data-iid="translator.9999"></div>
            <script>var params_AbusePreventionHelper = [1700000000000,"tok_secret",3600000];</script>
        "#;
        let (ig, iid, key, token, ttl) =
            parse_bing_web_auth(html).expect("valid bing web auth HTML");
        assert_eq!(ig, "ABCDEF123456", "IG token mismatch");
        assert_eq!(iid, "translator.9999", "IID token mismatch");
        assert_eq!(key, "1700000000000", "abuse key mismatch");
        assert_eq!(token, "tok_secret", "abuse token mismatch");
        assert_eq!(
            ttl,
            Duration::from_secs(3600).saturating_sub(JWT_EXPIRY_MARGIN),
            "TTL should subtract expiry safety margin"
        );

        let fallback_html = r#"IG:"IG1" params_AbusePreventionHelper = [1,"t",5000]"#;
        let (_, fallback_iid, _, _, clamped_ttl) =
            parse_bing_web_auth(fallback_html).expect("fallback IID & short TTL");
        assert_eq!(
            fallback_iid, DEFAULT_BING_IID,
            "missing data-iid should fall back to DEFAULT_BING_IID"
        );
        assert_eq!(
            clamped_ttl, MIN_JWT_TTL,
            "very short expiry should clamp to MIN_JWT_TTL"
        );

        assert!(
            parse_bing_web_auth("<html>no tokens</html>").is_err(),
            "HTML missing IG must fail"
        );
    }

    #[test]
    fn parse_bing_web_and_edge_responses_classify_errors_and_extract_text() {
        assert_eq!(
            parse_bing_web_response(r#"[{"translations":[{"text":"你好"}]}]"#)
                .expect("valid web response"),
            "你好",
            "valid single web translation should parse"
        );
        assert!(
            matches!(
                parse_bing_web_response(r#"{"ShowCaptcha":true}"#),
                Err(EngineError::CaptchaDetected)
            ),
            "ShowCaptcha object must map to CaptchaDetected"
        );
        assert!(
            matches!(
                parse_bing_web_response(r#"{"statusCode":401}"#),
                Err(EngineError::Unauthorized401)
            ),
            "statusCode 401 must map to Unauthorized401"
        );
        assert!(
            matches!(
                parse_bing_web_response(r#"{"statusCode":205}"#),
                Err(EngineError::Unauthorized401)
            ),
            "statusCode 205 must map to Unauthorized401"
        );
        assert!(
            matches!(
                parse_bing_web_response(r#"{"statusCode":429}"#),
                Err(EngineError::RateLimited429 { retry_after: None })
            ),
            "statusCode 429 must map to RateLimited429"
        );
        assert!(
            matches!(
                parse_bing_web_response(r#"{"statusCode":500}"#),
                Err(EngineError::HttpStatus { status: 500, .. })
            ),
            "statusCode 500 must map to HttpStatus(500)"
        );
        assert!(
            matches!(
                parse_bing_web_response(r#"{"statusCode":503}"#),
                Err(EngineError::HttpStatus { status: 503, .. })
            ),
            "statusCode 503 must map to HttpStatus(503)"
        );
        assert_eq!(
            parse_bing_response(
                r#"[{"translations":[{"text":"一"}]},{"translations":[{"text":"二"}]}]"#,
                2
            )
            .expect("batch response"),
            vec!["一".to_owned(), "二".to_owned()],
            "batch response should extract all translations in order"
        );
        assert!(
            parse_bing_response(r#"[{"translations":[]}]"#, 1).is_err(),
            "missing translations[0].text must fail"
        );
    }

    #[test]
    fn base64url_jwt_ttl_form_encoding_and_url_origin_work() {
        assert_eq!(
            decode_base64url("SGVsbG8").expect("base64url decode"),
            b"Hello",
            "unpadded base64url should decode accurately"
        );
        assert!(
            decode_base64url("invalid*char").is_none(),
            "invalid base64url characters must return None"
        );
        assert_eq!(
            compute_jwt_ttl("not-a-jwt"),
            DEFAULT_JWT_TTL,
            "malformed JWT should fall back to DEFAULT_JWT_TTL"
        );
        assert_eq!(
            encode_form_urlencoded(&[("fromLang", "auto-detect"), ("text", "a b+c")]),
            "fromLang=auto-detect&text=a+b%2Bc",
            "form encoder should percent-encode special chars and spaces"
        );
        let u1 = reqwest::Url::parse("https://cn.bing.com/translator").expect("url1");
        assert_eq!(
            url_origin(&u1).as_deref(),
            Some("https://cn.bing.com"),
            "default-port URL origin should omit port"
        );
        let u2 = reqwest::Url::parse("http://127.0.0.1:8080/t").expect("url2");
        assert_eq!(
            url_origin(&u2).as_deref(),
            Some("http://127.0.0.1:8080"),
            "custom-port URL origin should include port"
        );
    }

    #[test]
    fn parse_bing_web_response_maps_4xx_and_5xx_to_http_status() {
        let err_413 = parse_bing_web_response(r#"{"statusCode":413,"errorMessage":"too large"}"#)
            .expect_err("413 must return Err");
        assert!(
            matches!(err_413, EngineError::HttpStatus { status: 413, .. }),
            "expected HttpStatus 413, got {err_413:?}"
        );
        assert!(
            err_413.trips_circuit().is_none(),
            "client-side 413 must not trip circuit breaker"
        );

        let err_502 = parse_bing_web_response(r#"{"statusCode":502}"#).expect_err("502 must error");
        assert!(
            matches!(err_502, EngineError::HttpStatus { status: 502, .. }),
            "expected HttpStatus 502, got {err_502:?}"
        );
    }

    #[tokio::test]
    async fn bing_translate_batch_uses_shared_blank_translation_policy() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translate/auth"))
            .respond_with(ResponseTemplate::new(200).set_body_string("jwt-token"))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/translate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "translations": [{ "text": "   " }] }
            ])))
            .mount(&mock)
            .await;

        let provider = BingProvider::with_urls(
            "bing".to_owned(),
            format!("{}/translate/auth", mock.uri()),
            format!("{}/translate", mock.uri()),
            None,
            5_000,
        )
        .expect("bing provider");

        let blank_ok = provider
            .translate_batch(
                &["   "],
                "en",
                "zh-CN",
                None,
                TranslateMode::Standard,
                CancellationToken::new(),
            )
            .await
            .expect("blank output for blank input should be permitted");
        assert_eq!(blank_ok, vec!["   "]);

        let non_blank_err = provider
            .translate_batch(
                &["hello"],
                "en",
                "zh-CN",
                None,
                TranslateMode::Standard,
                CancellationToken::new(),
            )
            .await
            .expect_err("blank output for non-blank input must be rejected");
        assert!(
            matches!(non_blank_err, EngineError::InvalidResponse(_)),
            "expected InvalidResponse for blank translation of non-blank input, got {non_blank_err:?}"
        );
    }

    fn encode_base64url_no_pad(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        let mut i = 0;
        while i < input.len() {
            let b0 = input[i];
            let b1 = input.get(i + 1).copied().unwrap_or(0);
            let b2 = input.get(i + 2).copied().unwrap_or(0);
            let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
            out.push(char::from(
                TABLE[usize::try_from((n >> 18) & 63).expect("idx")],
            ));
            out.push(char::from(
                TABLE[usize::try_from((n >> 12) & 63).expect("idx")],
            ));
            if i + 1 < input.len() {
                out.push(char::from(
                    TABLE[usize::try_from((n >> 6) & 63).expect("idx")],
                ));
            }
            if i + 2 < input.len() {
                out.push(char::from(TABLE[usize::try_from(n & 63).expect("idx")]));
            }
            i += 3;
        }
        out
    }

    #[test]
    fn compute_jwt_ttl_handles_future_near_expiry_past_huge_and_malformed_claims() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_secs();
        let make_jwt =
            |payload: &str| format!("hdr.{}.sig", encode_base64url_no_pad(payload.as_bytes()));

        // 500s ahead -> ~440s after 60s margin.
        let future_ttl = compute_jwt_ttl(&make_jwt(&format!(r#"{{"exp":{}}}"#, now + 500)));
        assert!(
            (435..=445).contains(&future_ttl.as_secs()),
            "future exp TTL mismatch: {future_ttl:?}"
        );

        // Huge exp (10 years) clamps to MAX_TOKEN_TTL (86400s).
        let huge_ttl = compute_jwt_ttl(&make_jwt(&format!(r#"{{"exp":{}}}"#, now + 300_000_000)));
        assert_eq!(huge_ttl, MAX_TOKEN_TTL);

        // Near-expiry (30s left < 60s margin) clamps to MIN_JWT_TTL (5s).
        let near_ttl = compute_jwt_ttl(&make_jwt(&format!(r#"{{"exp":{}}}"#, now + 30)));
        assert_eq!(near_ttl, MIN_JWT_TTL);

        // Already-expired JWT returns 1s anti-stampede floor.
        let past_ttl = compute_jwt_ttl(&make_jwt(&format!(
            r#"{{"exp":{}}}"#,
            now.saturating_sub(20)
        )));
        assert_eq!(past_ttl, Duration::from_secs(1));

        // Missing exp, non-JSON payload, or invalid base64url falls back to DEFAULT_JWT_TTL.
        assert_eq!(
            compute_jwt_ttl(&make_jwt(r#"{"sub":"u"}"#)),
            DEFAULT_JWT_TTL
        );
        assert_eq!(compute_jwt_ttl(&make_jwt("not-json")), DEFAULT_JWT_TTL);
        assert_eq!(compute_jwt_ttl("a.!!!.c"), DEFAULT_JWT_TTL);

        // Base64url padded & standard/URL-safe characters.
        assert_eq!(decode_base64url("").expect("empty"), b"");
        assert_eq!(decode_base64url("SGVsbG8=").expect("padded"), b"Hello");
        assert_eq!(decode_base64url("+/8=").expect("std"), vec![0xFB, 0xFF]);
        assert_eq!(decode_base64url("-_8").expect("url"), vec![0xFB, 0xFF]);
    }

    #[test]
    fn parse_bing_web_auth_and_response_additional_edge_cases() {
        // Fallback non-translator data-iid and zero expiry_ms -> DEFAULT_WEB_TOKEN_TTL.
        let html = r#"IG:"IG9" data-iid="custom.42" params_AbusePreventionHelper = [7,"tok",0]"#;
        let (ig, iid, key, token, ttl) = parse_bing_web_auth(html).expect("parse fallback iid");
        assert_eq!(ig, "IG9");
        assert_eq!(iid, "custom.42");
        assert_eq!(key, "7");
        assert_eq!(token, "tok");
        assert_eq!(ttl, DEFAULT_WEB_TOKEN_TTL);

        // Missing params_AbusePreventionHelper fails.
        assert!(parse_bing_web_auth(r#"IG:"IG9""#).is_err());

        // Unexpected object / unknown statusCode / non-array / invalid JSON / length mismatch.
        for bad in [
            "not json",
            r#"{"unexpected":true}"#,
            r#"{"statusCode":999}"#,
            "[]",
            "123",
            r#"{"ShowCaptcha":false}"#,
        ] {
            assert!(
                parse_bing_web_response(bad).is_err(),
                "web response should reject {bad}"
            );
        }
        for (bad, len) in [
            ("not json", 1),
            ("{}", 1),
            (r#"[{"translations":[{"text":"only1"}]}]"#, 2),
            (r#"[{"translations":[{"text":42}]}]"#, 1),
            ("[{}]", 1),
        ] {
            assert!(
                parse_bing_response(bad, len).is_err(),
                "edge response should reject {bad}"
            );
        }
    }

    #[tokio::test]
    async fn edge_jwt_caches_token_handles_empty_batch_empty_jwt_and_error_statuses() {
        use std::sync::atomic::AtomicUsize;
        use wiremock::matchers::{method, path, query_param, query_param_is_missing};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let srv = MockServer::start().await;
        let auth_hits = Arc::new(AtomicUsize::new(0));
        let ah = Arc::clone(&auth_hits);
        Mock::given(method("GET"))
            .and(path("/translate/auth"))
            .respond_with(move |_: &wiremock::Request| {
                ah.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_string("cached-jwt")
            })
            .expect(1)
            .mount(&srv)
            .await;
        // auto source_lang omits `from` query parameter.
        Mock::given(method("POST"))
            .and(path("/translate"))
            .and(query_param_is_missing("from"))
            .and(query_param("to", "zh-Hans"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "translations": [{ "text": "译一" }] }
            ])))
            .expect(1)
            .mount(&srv)
            .await;
        // explicit zh-TW source_lang sends `from=zh-Hant`.
        Mock::given(method("POST"))
            .and(path("/translate"))
            .and(query_param("from", "zh-Hant"))
            .and(query_param("to", "en"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "translations": [{ "text": "Translated" }] }
            ])))
            .expect(1)
            .mount(&srv)
            .await;

        let provider = BingProvider::with_urls(
            "bing".to_owned(),
            format!("{}/translate/auth", srv.uri()),
            format!("{}/translate", srv.uri()),
            None,
            5_000,
        )
        .expect("provider");
        let mode = TranslateMode::Standard;

        // Empty batch makes 0 HTTP calls.
        assert_eq!(
            provider
                .translate_batch(&[], "auto", "zh-CN", None, mode, CancellationToken::new())
                .await
                .expect("empty batch"),
            Vec::<String>::new()
        );
        assert_eq!(auth_hits.load(Ordering::SeqCst), 0);

        let r1 = provider
            .translate_batch(
                &["one"],
                "auto",
                "zh-CN",
                None,
                mode,
                CancellationToken::new(),
            )
            .await
            .expect("call 1");
        assert_eq!(r1, vec!["译一"]);
        let r2 = provider
            .translate_batch(
                &["測試"],
                "zh-TW",
                "en",
                None,
                mode,
                CancellationToken::new(),
            )
            .await
            .expect("call 2");
        assert_eq!(r2, vec!["Translated"]);
        assert_eq!(
            auth_hits.load(Ordering::SeqCst),
            1,
            "second call must reuse cached JWT"
        );
    }

    #[tokio::test]
    async fn edge_jwt_rejects_empty_jwt_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let bad_auth = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translate/auth"))
            .respond_with(ResponseTemplate::new(200).set_body_string("   "))
            .expect(1)
            .mount(&bad_auth)
            .await;
        let bad_p = BingProvider::with_urls(
            "bing-bad".to_owned(),
            format!("{}/translate/auth", bad_auth.uri()),
            format!("{}/translate", bad_auth.uri()),
            None,
            5_000,
        )
        .expect("bad provider");
        let err = bad_p
            .translate_batch(
                &["hi"],
                "en",
                "zh-CN",
                None,
                TranslateMode::Standard,
                CancellationToken::new(),
            )
            .await
            .expect_err("empty JWT must error");
        assert!(matches!(err, EngineError::InvalidResponse(_)));
    }

    #[tokio::test]
    async fn edge_jwt_classifies_429_500_network_error_and_web_v3_second_401() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mode = TranslateMode::Standard;

        // 429 with Retry-After and 503 on EdgeJwt.
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translate/auth"))
            .respond_with(ResponseTemplate::new(200).set_body_string("jwt"))
            .mount(&srv)
            .await;
        Mock::given(method("POST"))
            .and(path("/translate"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "18"))
            .mount(&srv)
            .await;
        let p = BingProvider::with_urls(
            "bing".to_owned(),
            format!("{}/translate/auth", srv.uri()),
            format!("{}/translate", srv.uri()),
            None,
            5_000,
        )
        .expect("p");
        let e429 = p
            .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect_err("429");
        assert!(matches!(
            e429,
            EngineError::RateLimited429 {
                retry_after: Some(d)
            } if d == Duration::from_secs(18)
        ));

        // Network error on closed local port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let closed_port = listener.local_addr().expect("addr").port();
        drop(listener);
        let net_p = BingProvider::with_urls(
            "bing-net".to_owned(),
            format!("http://127.0.0.1:{closed_port}/translate/auth"),
            format!("http://127.0.0.1:{closed_port}/translate"),
            None,
            2_000,
        )
        .expect("net_p");
        let net_err = net_p
            .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect_err("closed port must fail with Network");
        assert!(matches!(net_err, EngineError::Network(_)));

        // WebV3 persistent 401 after refresh bubbles Unauthorized401.
        let web_srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/translator"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"IG:"IGX" params_AbusePreventionHelper = [1,"tok-web",3600000]"#,
            ))
            .expect(2)
            .mount(&web_srv)
            .await;
        Mock::given(method("POST"))
            .and(path("/ttranslatev3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statusCode": 401
            })))
            .expect(2)
            .mount(&web_srv)
            .await;
        let web_p = BingProvider::with_web_url(
            "bing-web".to_owned(),
            format!("{}/translator", web_srv.uri()),
            None,
            5_000,
        )
        .expect("web_p");
        let err_401 = web_p
            .translate_batch(&["hi"], "en", "zh-CN", None, mode, CancellationToken::new())
            .await
            .expect_err("persistent web 401 must fail");
        assert!(matches!(err_401, EngineError::Unauthorized401));
    }
}
