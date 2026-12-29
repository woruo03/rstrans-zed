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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_error_display_equality_and_std_error() {
        let not_synced = ExtractError::DocumentNotSynced("file:///missing.rs".to_owned());
        assert_eq!(
            not_synced.to_string(),
            "document not synced: file:///missing.rs",
            "DocumentNotSynced display format"
        );
        assert_eq!(
            not_synced.clone(),
            not_synced,
            "DocumentNotSynced clone equality"
        );

        let parse_failed = ExtractError::ParseFailed {
            language: "rust".to_owned(),
            message: "tree-sitter returned no syntax tree".to_owned(),
        };
        assert_eq!(
            parse_failed.to_string(),
            "parse error for language rust: tree-sitter returned no syntax tree",
            "ParseFailed display format"
        );
        assert_ne!(not_synced, parse_failed, "distinct variants are not equal");

        let err_ref: &dyn std::error::Error = &parse_failed;
        assert!(
            err_ref.source().is_none(),
            "ExtractError variants have no nested source"
        );
    }
}
