//! Request, response, and notification payload types for `rstrans`.

use serde::{Deserialize, Serialize};

use crate::config::{
    HoverDisplayMode, LogLevel, MarkdownViewMode, NamingStyle, ProviderType, RuntimeConfig,
};

/// Zero-based UTF-16 document position matching LSP conventions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    /// Zero-based line index.
    pub line: u32,
    /// Zero-based UTF-16 character offset on the line.
    pub character: u32,
}

/// Half-open document range `[start, end)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Range {
    /// Inclusive start position.
    pub start: Position,
    /// Exclusive end position.
    pub end: Position,
}

/// Response to `system/ping`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingResponse {
    /// Daemon crate version string.
    pub version: String,
    /// Daemon uptime in whole seconds.
    pub uptime_secs: u64,
}

/// Parameters for `config/update`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigUpdateParams {
    /// New active runtime configuration.
    pub config: RuntimeConfig,
    /// Active workspace root paths from the editor.
    #[serde(default)]
    pub workspace_roots: Vec<String>,
}

/// Response to `config/update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigUpdateResponse {
    /// Enabled provider IDs now active in routing order.
    pub active_providers: Vec<String>,
    /// Provider IDs whose circuit breakers were reset due to config change.
    pub reset_breakers: Vec<String>,
}

/// Parameters for `doc/sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocSyncParams {
    /// Document URI string.
    pub uri: String,
    /// Monotonic document version number.
    pub version: i32,
    /// Editor language identifier (e.g. `"rust"`, `"typescript"`).
    pub language_id: String,
    /// Full UTF-8 document contents.
    pub text: String,
}

/// Parameters for `doc/close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocCloseParams {
    /// Document URI to evict from daemon memory.
    pub uri: String,
}

/// Kind of source content resolved for a hover translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HoverTargetKind {
    /// Explicit editor text selection.
    Selection,
    /// Comment extracted from syntax tree.
    Comment,
    /// String literal extracted from syntax tree.
    StringLiteral,
    /// Documentation Markdown supplied by another LSP server.
    Lsp,
    /// Editor diagnostic message at the cursor.
    Diagnostic,
}

/// Parameters for `translate/hover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HoverRequest {
    /// Document URI containing the hover position.
    pub uri: String,
    /// Optional expected document version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Cursor position that triggered hover.
    pub position: Position,
    /// Optional active selection range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Range>,
    /// Optional raw LSP hover Markdown content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp_markdown: Option<String>,
    /// Diagnostic messages overlapping the hover position.
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

/// Response to `translate/hover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HoverResponse {
    /// Kind of item that was translated.
    pub target_kind: HoverTargetKind,
    /// Document range corresponding to the translated item, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
    /// Original source text.
    pub original_text: String,
    /// Translated text.
    pub translated_text: String,
    /// Effective display mode for rendering.
    pub display_mode: HoverDisplayMode,
    /// ID of the provider that served the translation.
    pub provider_id: String,
    /// Whether the result came from cache.
    pub from_cache: bool,
    /// Optional ready-to-apply inline replacement text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_text: Option<String>,
    /// Whether translation was skipped (e.g. already in target language).
    pub skipped: bool,
}

/// Parameters for `translate/viewport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewportRequest {
    /// Document URI to translate.
    pub uri: String,
    /// Optional expected document version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Currently visible editor line ranges.
    #[serde(default)]
    pub visible_ranges: Vec<Range>,
    /// Optional prefetch buffer line count override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_lines: Option<u32>,
    /// Optional line wrapping width override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_line_width: Option<usize>,
}

/// Single rendered line inside a translated comment block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderedCommentLine {
    /// Zero-based line index in the document.
    pub line: u32,
    /// Wrapped translated line text.
    pub text: String,
}

/// Translated comment block returned for browse-mode rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderedComment {
    /// Full document range spanned by the comment block.
    pub block_range: Range,
    /// Individual wrapped lines aligned with the original comment block.
    pub lines: Vec<RenderedCommentLine>,
    /// Full unwrapped translation string.
    pub full_translation: String,
    /// Provider ID that produced the translation.
    pub provider_id: String,
    /// Whether the result came from cache.
    pub from_cache: bool,
}

/// Response to `translate/viewport`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewportResponse {
    /// Translated comment blocks intersecting the requested viewport.
    pub comments: Vec<RenderedComment>,
    /// Number of comment blocks skipped because they matched the target language.
    pub skipped_target_lang: usize,
    /// Number of blocks served from cache.
    pub cache_hits: usize,
    /// Number of blocks translated via network requests.
    pub network_translated: usize,
    /// Whether all providers are currently cooling down.
    pub all_providers_cooling: bool,
    /// Earliest retry delay in seconds when all providers are cooling down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_after_secs: Option<u64>,
}

/// Parameters for `translate/replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceRequest {
    /// Document URI containing the target text.
    pub uri: String,
    /// Optional expected document version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Optional explicit selection range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Range>,
    /// Caret position used when no selection is provided.
    pub position: Position,
}

/// Response to `translate/replace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceResponse {
    /// Document range to replace.
    pub range: Range,
    /// Original text in `range`.
    pub original_text: String,
    /// Raw translated text.
    pub translated_text: String,
    /// Final formatted text (with comment prefixes/indentation preserved when enabled).
    pub replacement_text: String,
    /// Resolved target language code used for this replacement.
    pub target_lang: String,
    /// Provider ID that served the translation.
    pub provider_id: String,
    /// Whether the result came from cache.
    pub from_cache: bool,
}

/// Parameters for `translate/varName`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VarNameRequest {
    /// Source phrase to translate into identifier candidates.
    pub text: String,
}

/// Single formatted identifier candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VarNameCandidate {
    /// Naming convention applied to this candidate.
    pub style: NamingStyle,
    /// Formatted identifier name.
    pub name: String,
}

/// Response to `translate/varName`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VarNameResponse {
    /// Intermediate English phrase produced by translation.
    pub english_phrase: String,
    /// Formatted identifier candidates in requested styles.
    pub candidates: Vec<VarNameCandidate>,
    /// Provider ID that served the translation.
    pub provider_id: String,
    /// Whether the result came from cache.
    pub from_cache: bool,
}

/// Parameters for `translate/text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextTranslateRequest {
    /// Text to translate.
    pub text: String,
    /// Optional source language code override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_lang: Option<String>,
    /// Optional target language code override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lang: Option<String>,
    /// Optional override controlling whether history is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_history: Option<bool>,
}

/// Response to `translate/text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextTranslateResponse {
    /// Translated output text.
    pub translated_text: String,
    /// Detected or resolved source language code.
    pub detected_source_lang: String,
    /// Effective target language code.
    pub target_lang: String,
    /// Provider ID that served the translation.
    pub provider_id: String,
    /// Whether the result came from cache.
    pub from_cache: bool,
}

/// Parameters for `markdown/render`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownRenderRequest {
    /// Document URI of the Markdown file.
    pub uri: String,
    /// Optional expected document version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Optional view mode override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_mode: Option<MarkdownViewMode>,
    /// Content hashes already rendered on the client side.
    #[serde(default)]
    pub known_block_hashes: Vec<String>,
}

/// Incremental HTML patch for a single Markdown AST block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownBlockPatch {
    /// Stable content hash identifying this block.
    pub hash: String,
    /// Zero-based starting line in the source document.
    pub start_line: u32,
    /// Zero-based ending line in the source document.
    pub end_line: u32,
    /// Rendered HTML snippet (empty when `unchanged` is `true`).
    pub html: String,
    /// Whether the client may reuse its cached HTML for this hash.
    pub unchanged: bool,
}

/// Response to `markdown/render`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkdownRenderResponse {
    /// Ordered list of block hashes representing the full document.
    pub block_order: Vec<String>,
    /// Per-block patches matching `block_order`.
    pub patches: Vec<MarkdownBlockPatch>,
    /// Effective view mode used for rendering.
    pub view_mode: MarkdownViewMode,
    /// Number of blocks served from translation cache.
    pub cache_hits: usize,
    /// Number of blocks translated via network requests.
    pub network_translated: usize,
}

/// Response to `cache/stats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStatsResponse {
    /// Entries currently stored in memory LRU cache.
    pub memory_entries: usize,
    /// Entries currently stored in SQLite disk cache.
    pub disk_entries: usize,
    /// Cumulative cache hits since daemon startup.
    pub hits: u64,
    /// Cumulative cache misses since daemon startup.
    pub misses: u64,
    /// Number of rows stored in the history table.
    pub history_entries: usize,
    /// SQLite database file size in bytes.
    pub db_size_bytes: u64,
}

/// Parameters for `history/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListRequest {
    /// Optional substring search query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Optional maximum number of entries to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Single recorded translation history entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    /// Monotonic SQLite row ID.
    pub id: i64,
    /// Original source text.
    pub source_text: String,
    /// Translated output text.
    pub translated_text: String,
    /// Source language code.
    pub source_lang: String,
    /// Target language code.
    pub target_lang: String,
    /// Provider ID that produced the translation.
    pub provider_id: String,
    /// Unix epoch timestamp in seconds.
    pub created_at: i64,
}

/// Response to `history/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListResponse {
    /// Matching history entries ordered newest first.
    pub entries: Vec<HistoryEntry>,
}

/// Current state of a provider circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CircuitBreakerStateKind {
    /// Normal operation; requests are permitted.
    Closed,
    /// Cooling down after repeated failures; requests are skipped.
    Open,
    /// Cooldown elapsed; allowing a single probe request.
    HalfOpen,
}

/// Health snapshot for a single configured provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    /// Provider instance identifier.
    pub id: String,
    /// Backend provider type.
    pub r#type: ProviderType,
    /// Whether the provider is enabled in config.
    pub enabled: bool,
    /// Current circuit breaker state.
    pub state: CircuitBreakerStateKind,
    /// Seconds remaining until retry if open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// Consecutive failures since last success.
    pub consecutive_failures: u32,
    /// Consecutive times the breaker tripped open.
    pub consecutive_trips: u32,
    /// Most recent error message observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Payload for the `rstrans/status` server notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusNotification {
    /// Status snapshot for all configured providers.
    pub providers: Vec<ProviderStatus>,
    /// Whether every enabled provider is currently cooling down.
    pub all_cooling: bool,
    /// Earliest cooldown expiry in seconds when `all_cooling` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_after_secs: Option<u64>,
    /// Provider ID currently preferred for routing, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider_id: Option<String>,
    /// Optional short human-readable status summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Connectivity test outcome for a single provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTestResult {
    /// Provider instance identifier.
    pub id: String,
    /// Whether the probe request succeeded.
    pub ok: bool,
    /// Round-trip latency in milliseconds.
    pub latency_ms: u64,
    /// Sample translated string when `ok` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_translation: Option<String>,
    /// Failure description when `ok` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response to `provider/test`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTestResponse {
    /// Probe results for each tested provider.
    pub results: Vec<ProviderTestResult>,
}

/// Payload for the `rstrans/log` server notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogNotification {
    /// Log severity level.
    pub level: LogLevel,
    /// Tracing target or subsystem name.
    pub target: String,
    /// Formatted log message.
    pub message: String,
}
