//! Errors produced during internal tree-sitter parsing.

use thiserror::Error;

/// Internal error returned when a tree-sitter parser fails to initialize or produce a syntax tree.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("parse error for language {language}: {message}")]
pub(crate) struct TsParseError {
    /// Normalized parser language identifier.
    pub(crate) language: String,
    /// Human-readable diagnostic message.
    pub(crate) message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_parse_error_display_equality_and_std_error() {
        let parse_failed = TsParseError {
            language: "rust".to_owned(),
            message: "tree-sitter returned no syntax tree".to_owned(),
        };
        assert_eq!(
            parse_failed.to_string(),
            "parse error for language rust: tree-sitter returned no syntax tree",
            "TsParseError display format"
        );
        assert_eq!(
            parse_failed.clone(),
            parse_failed,
            "TsParseError clone equality"
        );

        let other = TsParseError {
            language: "python".to_owned(),
            message: "incompatible grammar ABI".to_owned(),
        };
        assert_ne!(parse_failed, other, "distinct parse errors are not equal");

        let err_ref: &dyn std::error::Error = &parse_failed;
        assert!(
            err_ref.source().is_none(),
            "TsParseError has no nested source"
        );
    }
}
