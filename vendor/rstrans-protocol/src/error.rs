//! Error types and JSON-RPC error codes for the `rstrans` protocol.

use thiserror::Error;

/// Standard JSON-RPC 2.0 parse error code.
pub const PARSE_ERROR: i32 = -32700;
/// Standard JSON-RPC 2.0 invalid request error code.
pub const INVALID_REQUEST: i32 = -32600;
/// Standard JSON-RPC 2.0 method not found error code.
pub const METHOD_NOT_FOUND: i32 = -32601;
/// Standard JSON-RPC 2.0 invalid params error code.
pub const INVALID_PARAMS: i32 = -32602;
/// Standard JSON-RPC 2.0 internal error code.
pub const INTERNAL_ERROR: i32 = -32603;

/// Custom error code returned when a request is cancelled via `$/cancelRequest`.
pub const REQUEST_CANCELLED: i32 = -32800;
/// Custom error code returned when a requested document URI is not synced.
pub const DOCUMENT_NOT_SYNCED: i32 = -32001;
/// Custom error code returned when all enabled providers are rate-limited or cooling down.
pub const ALL_PROVIDERS_RATE_LIMITED: i32 = -32002;
/// Custom error code returned when a translation provider fails.
pub const PROVIDER_ERROR: i32 = -32003;
/// Custom error code returned when runtime configuration is invalid.
pub const INVALID_CONFIG: i32 = -32004;

/// Errors produced when decoding or validating `rstrans` protocol messages.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// Failed to parse or serialize JSON.
    #[error("invalid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// JSON-RPC `jsonrpc` version field did not match `"2.0"`.
    #[error("invalid JSON-RPC version: expected {expected:?}, found {found:?}")]
    InvalidVersion {
        /// Expected protocol version string.
        expected: &'static str,
        /// Version string found in the incoming message.
        found: String,
    },
    /// Required protocol field was missing.
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    /// Message shape was invalid for JSON-RPC 2.0.
    #[error("invalid message: {0}")]
    InvalidMessage(String),
    /// Configuration payload failed validation.
    #[error("invalid config: {0}")]
    InvalidConfig(String),
}
