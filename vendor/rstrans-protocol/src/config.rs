//! Runtime configuration schema mirroring VS Code `settings.json`.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

/// Supported translation provider backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProviderType {
    /// Google Translate mobile/web v2 endpoint.
    Google2,
    /// Google Translate legacy v1 endpoint.
    Google,
    /// Microsoft Bing Translator endpoint.
    Bing,
    /// OpenAI-compatible chat completions endpoint.
    OpenaiCompatible,
}

/// Per-provider token-bucket rate limit configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateLimitConfig {
    /// Maximum concurrent in-flight HTTP requests.
    pub max_concurrency: usize,
    /// Sustained request refill rate per second.
    pub requests_per_sec: f64,
    /// Maximum burst token capacity.
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 2,
            requests_per_sec: 4.0,
            burst: 8,
        }
    }
}

/// Per-provider batching thresholds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BatchConfig {
    /// Maximum items packed into a single provider request.
    pub max_items: usize,
    /// Maximum combined character count per batch request.
    pub max_chars: usize,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            max_items: 20,
            max_chars: 4000,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Configuration for a single translation provider instance.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    /// Unique identifier for this provider instance.
    pub id: String,
    /// Backend protocol implementation to use.
    pub r#type: ProviderType,
    /// Whether this provider participates in routing.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional mirror hostname override for web providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    /// Optional base URL override for custom or OpenAI-compatible endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Optional model identifier for LLM providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional VS Code `SecretStorage` key name for API key resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_secret: Option<String>,
    /// Optional environment variable name for API key resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Resolved API key value (redacted in `Debug` output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Optional rate limiter override for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimitConfig>,
    /// Optional batching override for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchConfig>,
    /// Optional HTTP request timeout override in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self.api_key.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ProviderConfig")
            .field("id", &self.id)
            .field("type", &self.r#type)
            .field("enabled", &self.enabled)
            .field("mirror", &self.mirror)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key_secret", &self.api_key_secret)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &redacted_key)
            .field("rate_limit", &self.rate_limit)
            .field("batch", &self.batch)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self::default_google()
    }
}

impl ProviderConfig {
    /// Return the default built-in `google` provider configuration.
    #[must_use]
    pub fn default_google() -> Self {
        Self {
            id: "google".to_owned(),
            r#type: ProviderType::Google,
            enabled: true,
            mirror: None,
            base_url: None,
            model: None,
            api_key_secret: None,
            api_key_env: None,
            api_key: None,
            rate_limit: None,
            batch: None,
            timeout_ms: None,
        }
    }
}

/// Source and target language settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LanguagesConfig {
    /// Source language code or `"auto"` for detection.
    pub source: String,
    /// Primary target language code.
    pub target: String,
    /// Secondary language code used for bidirectional replace.
    pub secondary: String,
    /// Skip translating segments already written in the target language.
    pub skip_if_target_lang: bool,
}

impl Default for LanguagesConfig {
    fn default() -> Self {
        Self {
            source: "auto".to_owned(),
            target: "en".to_owned(),
            secondary: "zh-CN".to_owned(),
            skip_if_target_lang: true,
        }
    }
}

/// Network transport settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NetworkConfig {
    /// Optional HTTP or SOCKS proxy URL.
    pub proxy: Option<String>,
    /// Default request timeout in milliseconds.
    pub timeout_ms: u64,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            proxy: None,
            timeout_ms: 15_000,
        }
    }
}

/// Circuit breaker backoff and threshold configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CircuitBreakerConfig {
    /// Base cooldown duration in seconds after non-CAPTCHA trips.
    pub base_cooldown_secs: u64,
    /// Base cooldown duration in seconds after CAPTCHA or HTML challenge trips
    /// (distinct from HTTP 429, which uses `base_cooldown_secs` and `Retry-After`).
    pub captcha_base_cooldown_secs: u64,
    /// Maximum cooldown cap in seconds.
    pub max_cooldown_secs: u64,
    /// Consecutive failures required to open the circuit breaker.
    pub failure_threshold: u32,
    /// Fractional random jitter applied to cooldown durations.
    pub jitter_ratio: f64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            base_cooldown_secs: 30,
            captcha_base_cooldown_secs: 60,
            max_cooldown_secs: 300,
            failure_threshold: 3,
            jitter_ratio: 0.1,
        }
    }
}

/// Translation cache capacity and TTL settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CacheConfig {
    /// Enable reading and writing cached translations.
    pub enabled: bool,
    /// Maximum entries kept in the in-memory LRU cache.
    pub max_memory_entries: usize,
    /// Maximum entries retained in the SQLite disk cache.
    pub max_disk_entries: usize,
    /// Entry time-to-live in days.
    pub ttl_days: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_memory_entries: 5_000,
            max_disk_entries: 100_000,
            ttl_days: 30,
        }
    }
}

/// Source extraction limits and filtering options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExtractConfig {
    /// Maximum document byte length eligible for tree-sitter parsing.
    pub max_file_size_bytes: usize,
    /// Merge contiguous single-line comments into one logical block.
    pub merge_adjacent_line_comments: bool,
    /// Ignore trivial string literals such as URLs, identifiers, or paths.
    pub filter_trivial_strings: bool,
}

impl Default for ExtractConfig {
    fn default() -> Self {
        Self {
            max_file_size_bytes: 2_097_152,
            merge_adjacent_line_comments: true,
            filter_trivial_strings: true,
        }
    }
}

/// How hover translations should be rendered relative to original text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HoverDisplayMode {
    /// Show only the translated text.
    #[default]
    Replace,
    /// Show the original text followed by the translation below it.
    AppendBelow,
    /// Show the translation above the original text.
    PrependAbove,
}

/// Hover translation feature settings.
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors VS Code settings.json hover flags"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HoverConfig {
    /// Enable automatic hover translation.
    pub enabled: bool,
    /// Hover debounce delay in milliseconds.
    pub debounce_ms: u64,
    /// Display mode for hover popups.
    pub content_mode: HoverDisplayMode,
    /// Translate comments on hover.
    pub translate_comments: bool,
    /// Translate string literals on hover.
    pub translate_strings: bool,
    /// Translate LSP hover documentation.
    pub translate_lsp: bool,
    /// Translate diagnostic messages on hover.
    pub translate_diagnostics: bool,
    /// Include an action link to replace the comment/selection inline.
    pub show_replace_action: bool,
}

impl Default for HoverConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            debounce_ms: 100,
            content_mode: HoverDisplayMode::Replace,
            translate_comments: true,
            translate_strings: true,
            translate_lsp: true,
            translate_diagnostics: true,
            show_replace_action: true,
        }
    }
}

/// Viewport comment browse-mode settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowseConfig {
    /// Whether global below-line comment contrast is enabled.
    pub enabled: bool,
    /// Extra lines above and below the visible range to prefetch.
    pub viewport_buffer_lines: u32,
    /// Scroll debounce delay in milliseconds.
    pub scroll_debounce_ms: u64,
    /// Target column width for wrapped comment lines.
    pub max_line_width: usize,
}

impl Default for BrowseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            viewport_buffer_lines: 15,
            scroll_debounce_ms: 300,
            max_line_width: 80,
        }
    }
}

/// Identifier naming convention for variable-name generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NamingStyle {
    /// `camelCase` identifier style.
    #[serde(rename = "camelCase")]
    CamelCase,
    /// `PascalCase` identifier style.
    #[serde(rename = "PascalCase")]
    PascalCase,
    /// `snake_case` identifier style.
    #[serde(rename = "snake_case")]
    SnakeCase,
    /// `SCREAMING_SNAKE_CASE` identifier style.
    #[serde(rename = "SCREAMING_SNAKE_CASE")]
    ScreamingSnakeCase,
    /// `kebab-case` identifier style.
    #[serde(rename = "kebab-case")]
    KebabCase,
}

impl NamingStyle {
    /// All supported naming styles in default display order.
    pub const ALL: [Self; 5] = [
        Self::CamelCase,
        Self::PascalCase,
        Self::SnakeCase,
        Self::ScreamingSnakeCase,
        Self::KebabCase,
    ];

    /// Return all supported naming styles in default display order.
    #[must_use]
    pub fn default_styles() -> Vec<Self> {
        Self::ALL.to_vec()
    }
}

/// Edit-assist settings for replacement and identifier generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EditAssistConfig {
    /// Automatically swap between target and secondary languages on replace.
    pub bidirectional_replace: bool,
    /// Preserve comment markers and indentation when replacing comments.
    pub preserve_comment_prefix: bool,
    /// Naming styles generated for variable-name translation.
    pub var_name_styles: Vec<NamingStyle>,
}

impl Default for EditAssistConfig {
    fn default() -> Self {
        Self {
            bidirectional_replace: true,
            preserve_comment_prefix: true,
            var_name_styles: NamingStyle::default_styles(),
        }
    }
}

/// Rendering mode for translated Markdown previews.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MarkdownViewMode {
    /// Show source and translation together per block.
    #[default]
    Bilingual,
    /// Show only the translated Markdown blocks.
    Replace,
}

/// Markdown preview translation settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MarkdownConfig {
    /// Default view mode for Markdown previews.
    pub default_view_mode: MarkdownViewMode,
    /// Edit debounce delay in milliseconds before re-rendering.
    pub edit_debounce_ms: u64,
    /// Keep editor and preview scroll positions synchronized.
    pub sync_scroll: bool,
}

impl Default for MarkdownConfig {
    fn default() -> Self {
        Self {
            default_view_mode: MarkdownViewMode::Bilingual,
            edit_debounce_ms: 400,
            sync_scroll: true,
        }
    }
}

/// Glossary and term-protection settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GlossaryConfig {
    /// Enable glossary protection and substitution.
    pub enabled: bool,
    /// Include the built-in technical terminology dictionary.
    pub use_builtin_tech_terms: bool,
    /// Terms that must be preserved verbatim during translation.
    pub do_not_translate: Vec<String>,
    /// Explicit source-to-target terminology overrides.
    pub terms: BTreeMap<String, String>,
}

impl Default for GlossaryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            use_builtin_tech_terms: true,
            do_not_translate: Vec::new(),
            terms: BTreeMap::new(),
        }
    }
}

/// Sidebar UI and history retention settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SidebarConfig {
    /// Record ad-hoc translations in persistent history.
    pub history_enabled: bool,
    /// Maximum number of history entries retained.
    pub max_history_entries: usize,
}

impl Default for SidebarConfig {
    fn default() -> Self {
        Self {
            history_enabled: true,
            max_history_entries: 200,
        }
    }
}

/// Daemon log verbosity level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogLevel {
    /// Error events only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Informational lifecycle and summary logs.
    #[default]
    Info,
    /// Detailed debugging output.
    Debug,
    /// Verbose trace output.
    Trace,
}

/// Logging configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LoggingConfig {
    /// Active log filter level.
    pub level: LogLevel,
}

fn default_providers() -> Vec<ProviderConfig> {
    vec![ProviderConfig::default_google()]
}

/// Complete runtime configuration synchronized to the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RuntimeConfig {
    /// Ordered list of configured translation providers.
    pub providers: Vec<ProviderConfig>,
    /// Language pair and skipping settings.
    pub languages: LanguagesConfig,
    /// HTTP proxy and timeout settings.
    pub network: NetworkConfig,
    /// Circuit breaker settings.
    pub circuit_breaker: CircuitBreakerConfig,
    /// Cache capacity and retention settings.
    pub cache: CacheConfig,
    /// Tree-sitter extraction settings.
    pub extract: ExtractConfig,
    /// Hover translation settings.
    pub hover: HoverConfig,
    /// Browse-mode viewport settings.
    pub browse: BrowseConfig,
    /// Edit-assist replacement and naming settings.
    pub edit_assist: EditAssistConfig,
    /// Markdown preview settings.
    pub markdown: MarkdownConfig,
    /// Glossary and term-protection settings.
    pub glossary: GlossaryConfig,
    /// Sidebar and history settings.
    pub sidebar: SidebarConfig,
    /// Daemon logging settings.
    pub logging: LoggingConfig,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            providers: default_providers(),
            languages: LanguagesConfig::default(),
            network: NetworkConfig::default(),
            circuit_breaker: CircuitBreakerConfig::default(),
            cache: CacheConfig::default(),
            extract: ExtractConfig::default(),
            hover: HoverConfig::default(),
            browse: BrowseConfig::default(),
            edit_assist: EditAssistConfig::default(),
            markdown: MarkdownConfig::default(),
            glossary: GlossaryConfig::default(),
            sidebar: SidebarConfig::default(),
            logging: LoggingConfig::default(),
        }
    }
}

impl RuntimeConfig {
    /// Validate runtime configuration invariants before applying hot reloads.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidConfig`] if any provider ID or numeric
    /// configuration parameter violates its required bounds.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.languages.source.trim().is_empty() {
            return Err(ProtocolError::InvalidConfig(
                "languages.source must not be empty".to_owned(),
            ));
        }
        if self.languages.target.trim().is_empty() {
            return Err(ProtocolError::InvalidConfig(
                "languages.target must not be empty".to_owned(),
            ));
        }

        let mut seen_ids = HashSet::with_capacity(self.providers.len());
        for provider in &self.providers {
            validate_provider(provider, &mut seen_ids)?;
        }

        if self.network.timeout_ms == 0 {
            return Err(ProtocolError::InvalidConfig(
                "network.timeoutMs must be > 0".to_owned(),
            ));
        }

        validate_circuit_breaker(&self.circuit_breaker)?;

        if self.cache.ttl_days < 1 {
            return Err(ProtocolError::InvalidConfig(
                "cache.ttlDays must be >= 1".to_owned(),
            ));
        }
        if self.extract.max_file_size_bytes < 1024 {
            return Err(ProtocolError::InvalidConfig(
                "extract.maxFileSizeBytes must be >= 1024".to_owned(),
            ));
        }
        if self.browse.max_line_width < 20 {
            return Err(ProtocolError::InvalidConfig(
                "browse.maxLineWidth must be >= 20".to_owned(),
            ));
        }
        if self.sidebar.max_history_entries < 1 {
            return Err(ProtocolError::InvalidConfig(
                "sidebar.maxHistoryEntries must be >= 1".to_owned(),
            ));
        }

        Ok(())
    }
}

fn validate_provider<'a>(
    provider: &'a ProviderConfig,
    seen_ids: &mut HashSet<&'a str>,
) -> Result<(), ProtocolError> {
    let trimmed_id = provider.id.trim();
    if trimmed_id.is_empty() {
        return Err(ProtocolError::InvalidConfig(
            "provider id must not be empty".to_owned(),
        ));
    }
    if provider.id != trimmed_id {
        return Err(ProtocolError::InvalidConfig(format!(
            "provider id must not have leading or trailing whitespace: {:?}",
            provider.id
        )));
    }
    if !seen_ids.insert(trimmed_id) {
        return Err(ProtocolError::InvalidConfig(format!(
            "duplicate provider id: {trimmed_id}"
        )));
    }
    if provider.timeout_ms == Some(0) {
        return Err(ProtocolError::InvalidConfig(format!(
            "provider '{}' timeoutMs must be > 0",
            provider.id
        )));
    }
    if let Some(rl) = &provider.rate_limit {
        if rl.max_concurrency < 1 {
            return Err(ProtocolError::InvalidConfig(format!(
                "provider '{}' rateLimit.maxConcurrency must be >= 1",
                provider.id
            )));
        }
        if !rl.requests_per_sec.is_finite() || rl.requests_per_sec <= 0.0 {
            return Err(ProtocolError::InvalidConfig(format!(
                "provider '{}' rateLimit.requestsPerSec must be finite and > 0",
                provider.id
            )));
        }
        if rl.burst < 1 {
            return Err(ProtocolError::InvalidConfig(format!(
                "provider '{}' rateLimit.burst must be >= 1",
                provider.id
            )));
        }
    }
    if let Some(batch) = &provider.batch {
        if batch.max_items < 1 {
            return Err(ProtocolError::InvalidConfig(format!(
                "provider '{}' batch.maxItems must be >= 1",
                provider.id
            )));
        }
        if batch.max_chars < 1 {
            return Err(ProtocolError::InvalidConfig(format!(
                "provider '{}' batch.maxChars must be >= 1",
                provider.id
            )));
        }
    }
    Ok(())
}

fn validate_circuit_breaker(cb: &CircuitBreakerConfig) -> Result<(), ProtocolError> {
    if cb.base_cooldown_secs < 1 {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.baseCooldownSecs must be >= 1".to_owned(),
        ));
    }
    if cb.captcha_base_cooldown_secs < 1 {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.captchaBaseCooldownSecs must be >= 1".to_owned(),
        ));
    }
    if cb.max_cooldown_secs < 1 {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.maxCooldownSecs must be >= 1".to_owned(),
        ));
    }
    if cb.failure_threshold < 1 {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.failureThreshold must be >= 1".to_owned(),
        ));
    }
    if !cb.jitter_ratio.is_finite() || !(0.0..=0.5).contains(&cb.jitter_ratio) {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.jitterRatio must be finite and within 0.0..=0.5".to_owned(),
        ));
    }
    if cb.max_cooldown_secs < cb.base_cooldown_secs {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.maxCooldownSecs must be >= circuitBreaker.baseCooldownSecs".to_owned(),
        ));
    }
    if cb.max_cooldown_secs < cb.captcha_base_cooldown_secs {
        return Err(ProtocolError::InvalidConfig(
            "circuitBreaker.maxCooldownSecs must be >= circuitBreaker.captchaBaseCooldownSecs"
                .to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BatchConfig, ProviderConfig, RateLimitConfig, RuntimeConfig};
    use crate::error::ProtocolError;

    #[test]
    fn validate_accepts_default_and_empty_providers() {
        let cfg = RuntimeConfig::default();
        assert!(cfg.validate().is_ok(), "default config must validate");

        let mut empty_providers = RuntimeConfig::default();
        empty_providers.providers.clear();
        assert!(
            empty_providers.validate().is_ok(),
            "empty providers list must remain allowed"
        );
    }

    #[test]
    fn validate_rejects_invalid_global_bounds_and_languages() {
        let mut empty_source = RuntimeConfig::default();
        empty_source.languages.source = "   ".to_owned();
        assert!(
            matches!(
                empty_source.validate(),
                Err(ProtocolError::InvalidConfig(_))
            ),
            "empty/whitespace languages.source rejected"
        );

        let mut empty_target = RuntimeConfig::default();
        empty_target.languages.target = String::new();
        assert!(
            matches!(
                empty_target.validate(),
                Err(ProtocolError::InvalidConfig(_))
            ),
            "empty languages.target rejected"
        );

        let mut zero_timeout = RuntimeConfig::default();
        zero_timeout.network.timeout_ms = 0;
        assert!(
            zero_timeout.validate().is_err(),
            "network timeoutMs=0 rejected"
        );

        let mut bad_ttl = RuntimeConfig::default();
        bad_ttl.cache.ttl_days = 0;
        assert!(bad_ttl.validate().is_err(), "cache ttl_days=0 rejected");

        let mut bad_file_size = RuntimeConfig::default();
        bad_file_size.extract.max_file_size_bytes = 1023;
        assert!(
            bad_file_size.validate().is_err(),
            "max_file_size_bytes < 1024 rejected"
        );

        let mut bad_line_width = RuntimeConfig::default();
        bad_line_width.browse.max_line_width = 19;
        assert!(
            bad_line_width.validate().is_err(),
            "max_line_width < 20 rejected"
        );

        let mut bad_history = RuntimeConfig::default();
        bad_history.sidebar.max_history_entries = 0;
        assert!(
            bad_history.validate().is_err(),
            "max_history_entries=0 rejected"
        );
    }

    #[test]
    fn validate_rejects_invalid_provider_ids_rate_limits_and_batches() {
        let mut empty_id = RuntimeConfig::default();
        empty_id.providers[0].id = "   ".to_owned();
        assert!(empty_id.validate().is_err(), "empty provider id rejected");

        let mut padded_id = RuntimeConfig::default();
        padded_id.providers[0].id = " google ".to_owned();
        assert!(
            matches!(padded_id.validate(), Err(ProtocolError::InvalidConfig(_))),
            "whitespace-padded provider id rejected"
        );

        let mut dup = RuntimeConfig::default();
        let p1 = dup.providers[0].clone();
        dup.providers.push(p1);
        assert!(
            matches!(dup.validate(), Err(ProtocolError::InvalidConfig(_))),
            "duplicate provider id rejected"
        );

        let mut padded_dup = RuntimeConfig::default();
        let mut p2 = ProviderConfig::default_google();
        p2.id = " google ".to_owned();
        padded_dup.providers.push(p2);
        assert!(
            matches!(padded_dup.validate(), Err(ProtocolError::InvalidConfig(_))),
            "whitespace-padded duplicate provider id rejected"
        );

        let mut zero_timeout = RuntimeConfig::default();
        zero_timeout.providers[0].timeout_ms = Some(0);
        assert!(
            zero_timeout.validate().is_err(),
            "provider timeoutMs=0 rejected"
        );

        for bad_rl in [
            RateLimitConfig {
                max_concurrency: 0,
                requests_per_sec: 1.0,
                burst: 1,
            },
            RateLimitConfig {
                max_concurrency: 1,
                requests_per_sec: f64::NAN,
                burst: 1,
            },
            RateLimitConfig {
                max_concurrency: 1,
                requests_per_sec: f64::INFINITY,
                burst: 1,
            },
            RateLimitConfig {
                max_concurrency: 1,
                requests_per_sec: -1.0,
                burst: 1,
            },
            RateLimitConfig {
                max_concurrency: 1,
                requests_per_sec: 0.0,
                burst: 1,
            },
            RateLimitConfig {
                max_concurrency: 1,
                requests_per_sec: 1.0,
                burst: 0,
            },
        ] {
            let mut cfg = RuntimeConfig::default();
            cfg.providers[0].rate_limit = Some(bad_rl);
            assert!(cfg.validate().is_err(), "invalid rate_limit rejected");
        }

        let mut bad_batch = RuntimeConfig::default();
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
    }

    #[test]
    fn validate_checks_circuit_breaker_bounds() {
        let mut cfg = RuntimeConfig::default();
        for bad_jitter in [0.6, -0.1, f64::NAN, f64::INFINITY] {
            cfg.circuit_breaker.jitter_ratio = bad_jitter;
            assert!(
                cfg.validate().is_err(),
                "invalid jitter_ratio {bad_jitter} rejected"
            );
        }
        cfg.circuit_breaker.jitter_ratio = 0.5;
        assert!(cfg.validate().is_ok(), "jitter_ratio == 0.5 accepted");

        cfg.circuit_breaker.base_cooldown_secs = 0;
        assert!(cfg.validate().is_err(), "base_cooldown_secs == 0 rejected");
        cfg.circuit_breaker.base_cooldown_secs = 30;
        cfg.circuit_breaker.captcha_base_cooldown_secs = 0;
        assert!(
            cfg.validate().is_err(),
            "captcha_base_cooldown_secs == 0 rejected"
        );
        cfg.circuit_breaker.captcha_base_cooldown_secs = 60;
        cfg.circuit_breaker.max_cooldown_secs = 0;
        assert!(cfg.validate().is_err(), "max_cooldown_secs == 0 rejected");
        cfg.circuit_breaker.max_cooldown_secs = cfg.circuit_breaker.base_cooldown_secs - 1;
        assert!(
            cfg.validate().is_err(),
            "max_cooldown_secs < base_cooldown_secs rejected"
        );
        cfg.circuit_breaker.max_cooldown_secs = cfg.circuit_breaker.captcha_base_cooldown_secs - 1;
        assert!(
            cfg.validate().is_err(),
            "max_cooldown_secs < captcha_base_cooldown_secs rejected"
        );
        cfg.circuit_breaker.max_cooldown_secs = 300;
        cfg.circuit_breaker.failure_threshold = 0;
        assert!(cfg.validate().is_err(), "failure_threshold=0 rejected");
    }
}
