//! Error types for the multi-tier translation cache and history store.

use thiserror::Error;

/// Errors returned by [`crate::TranslationCache`] operations.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum CacheError {
    /// Underlying SQLite operation failed.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Filesystem I/O failed while preparing or inspecting the database file.
    #[error("cache I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The dedicated SQLite worker thread has already shut down.
    #[error("cache worker thread is closed")]
    WorkerClosed,
    /// The dedicated SQLite worker thread panicked.
    #[error("cache worker thread panicked")]
    WorkerPanicked,
    /// An internal mutex was poisoned by a panic in another thread.
    #[error("cache lock poisoned")]
    LockPoisoned,
    /// Database returned a value outside the expected numeric range.
    #[error("invalid cache data: {0}")]
    InvalidData(String),
    /// Database schema version is newer than this binary supports.
    #[error("unsupported cache schema version: {0}")]
    UnsupportedSchemaVersion(i64),
    /// Cache shutdown failed on an earlier or concurrent invocation.
    #[error("cache shutdown failed: {0}")]
    ShutdownFailed(String),
}
