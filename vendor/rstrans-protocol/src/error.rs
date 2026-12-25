//! Error types for the `rstrans` configuration and protocol contracts.

use thiserror::Error;

/// Errors produced when validating `rstrans` configuration.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolError {
    /// Configuration payload failed validation.
    #[error("invalid config: {0}")]
    InvalidConfig(String),
}
