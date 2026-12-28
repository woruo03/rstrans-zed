//! Errors produced during document indexing, parsing, and span lookup.

use thiserror::Error;

/// Errors returned by `rstrans-extract` operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ExtractError {
    /// The requested document URI has not been synchronized into `DocStore`.
    #[error("document not synced: {0}")]
    DocumentNotSynced(String),
    /// A tree-sitter parser failed to initialize or produce a syntax tree.
    #[error("parse error for language {language}: {message}")]
    ParseFailed {
        /// Normalized parser language identifier.
        language: String,
        /// Human-readable diagnostic message.
        message: String,
    },
}
