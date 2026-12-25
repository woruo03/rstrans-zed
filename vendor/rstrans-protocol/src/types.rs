//! Shared geometry, document-sync, cache-stats, and provider-status DTOs for `rstrans`.

use serde::{Deserialize, Serialize};

use crate::config::ProviderType;

/// Zero-based UTF-16 document position matching LSP conventions.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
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

/// Parameters for synchronizing a document into `rstrans-extract`.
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

/// Snapshot of translation cache statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStatsResponse {
    /// Entries currently stored in memory LRU cache.
    pub memory_entries: usize,
    /// Entries currently stored in SQLite disk cache.
    pub disk_entries: usize,
    /// Cumulative cache hits since startup.
    pub hits: u64,
    /// Cumulative cache misses since startup.
    pub misses: u64,
    /// SQLite database file size in bytes.
    pub db_size_bytes: u64,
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

/// Health snapshot across all configured providers.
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
