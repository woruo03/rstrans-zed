//! Error types for the multi-tier translation cache.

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
    /// Database schema version is outside the range supported by this binary.
    #[error("unsupported cache schema version: {0}")]
    UnsupportedSchemaVersion(i64),
    /// Cache shutdown failed (reported to the failing caller and any concurrent or subsequent callers).
    #[error("cache shutdown failed: {0}")]
    ShutdownFailed(String),
}

impl CacheError {
    /// Return `true` when this error indicates a corrupt or non-SQLite database file.
    #[must_use]
    pub fn is_corrupt_database(&self) -> bool {
        let Self::Sqlite(err) = self else {
            return false;
        };
        if matches!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
        ) {
            return true;
        }
        let msg = err.to_string().to_ascii_lowercase();
        msg.contains("not a database")
            || msg.contains("malformed")
            || msg.contains("corrupt")
            || msg.contains("file is encrypted")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_corrupt_database_classifies_sqlite_codes_and_non_corrupt_errors() {
        let corrupt = CacheError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            None,
        ));
        assert!(
            corrupt.is_corrupt_database(),
            "SQLITE_CORRUPT must be detected"
        );

        let notadb = CacheError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
            None,
        ));
        assert!(
            notadb.is_corrupt_database(),
            "SQLITE_NOTADB must be detected"
        );

        let busy = CacheError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert!(
            !busy.is_corrupt_database(),
            "SQLITE_BUSY must not be treated as corrupt"
        );
        assert!(
            !CacheError::WorkerClosed.is_corrupt_database(),
            "non-SQLite error must not be treated as corrupt"
        );
    }

    #[test]
    fn is_corrupt_database_matches_message_heuristics_and_rejects_other_variants() {
        for msg in [
            "file is not a database",
            "database disk image is MALFORMED",
            "btree page is CORRUPT",
            "File Is Encrypted or is not valid",
        ] {
            let err = CacheError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some(msg.to_owned()),
            ));
            assert!(
                err.is_corrupt_database(),
                "message heuristic {msg:?} must classify as corrupt"
            );
        }

        let generic_sql = CacheError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("no such table: missing".to_owned()),
        ));
        assert!(
            !generic_sql.is_corrupt_database(),
            "unrelated SQLite error message must not classify as corrupt"
        );

        let non_sqlite_variants = [
            CacheError::Io(std::io::Error::other("disk full")),
            CacheError::WorkerClosed,
            CacheError::WorkerPanicked,
            CacheError::LockPoisoned,
            CacheError::InvalidData("negative count".to_owned()),
            CacheError::UnsupportedSchemaVersion(99),
            CacheError::ShutdownFailed("checkpoint failed".to_owned()),
        ];
        for err in non_sqlite_variants {
            assert!(
                !err.is_corrupt_database(),
                "non-SQLite variant {err:?} must not classify as corrupt"
            );
        }
    }

    #[test]
    fn cache_error_display_messages_are_descriptive() {
        assert!(
            CacheError::Io(std::io::Error::other("boom"))
                .to_string()
                .contains("boom")
        );
        assert!(
            CacheError::WorkerClosed
                .to_string()
                .contains("worker thread is closed")
        );
        assert!(
            CacheError::WorkerPanicked
                .to_string()
                .contains("worker thread panicked")
        );
        assert!(CacheError::LockPoisoned.to_string().contains("poisoned"));
        assert!(
            CacheError::InvalidData("bad row".to_owned())
                .to_string()
                .contains("bad row")
        );
        assert!(
            CacheError::UnsupportedSchemaVersion(-5)
                .to_string()
                .contains("-5")
        );
        assert!(
            CacheError::ShutdownFailed("wal busy".to_owned())
                .to_string()
                .contains("wal busy")
        );
    }
}
