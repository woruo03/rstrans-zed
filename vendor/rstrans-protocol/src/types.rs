//! Shared geometry, document-sync, cache-stats, and circuit-breaker DTOs for `rstrans`.

use serde::{Deserialize, Serialize};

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
