//! JSON-RPC 2.0 framing, identifiers, notifications, and method constants.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

use crate::error::ProtocolError;

/// JSON-RPC protocol version used by all messages.
pub const JSONRPC_VERSION: &str = "2.0";

/// JSON-RPC method names and notification names.
pub mod methods {
    /// Health check request.
    pub const SYSTEM_PING: &str = "system/ping";
    /// Graceful daemon shutdown request.
    pub const SYSTEM_SHUTDOWN: &str = "system/shutdown";
    /// Replace active runtime configuration.
    pub const CONFIG_UPDATE: &str = "config/update";
    /// Synchronize full document text and version.
    pub const DOC_SYNC: &str = "doc/sync";
    /// Remove a closed document from memory.
    pub const DOC_CLOSE: &str = "doc/close";
    /// Translate content under hover cursor or selection.
    pub const TRANSLATE_HOVER: &str = "translate/hover";
    /// Translate visible comment blocks for browse mode.
    pub const TRANSLATE_VIEWPORT: &str = "translate/viewport";
    /// Translate comment or selection for in-place replacement.
    pub const TRANSLATE_REPLACE: &str = "translate/replace";
    /// Generate English identifier candidates in configured naming styles.
    pub const TRANSLATE_VAR_NAME: &str = "translate/varName";
    /// Translate arbitrary text directly.
    pub const TRANSLATE_TEXT: &str = "translate/text";
    /// Render Markdown blocks incrementally with optional translations.
    pub const MARKDOWN_RENDER: &str = "markdown/render";
    /// Return cache and history statistics.
    pub const CACHE_STATS: &str = "cache/stats";
    /// Clear translation cache entries.
    pub const CACHE_CLEAR: &str = "cache/clear";
    /// Query translation history entries.
    pub const HISTORY_LIST: &str = "history/list";
    /// Clear translation history entries.
    pub const HISTORY_CLEAR: &str = "history/clear";
    /// Return current status and circuit-breaker state for providers.
    pub const PROVIDER_STATUS: &str = "provider/status";
    /// Reset circuit breakers for providers.
    pub const PROVIDER_RESET_BREAKERS: &str = "provider/resetBreakers";
    /// Run a connectivity probe against configured providers.
    pub const PROVIDER_TEST: &str = "provider/test";

    /// Notification cancelling an in-flight request by ID.
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";
    /// Server-to-client notification reporting provider status changes.
    pub const STATUS: &str = "rstrans/status";
    /// Server-to-client notification streaming structured log lines.
    pub const LOG: &str = "rstrans/log";
}

/// JSON-RPC request identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Numeric request ID.
    Number(i64),
    /// String request ID.
    String(String),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(value) => write!(f, "{value}"),
            Self::String(value) => f.write_str(value),
        }
    }
}

fn deserialize_jsonrpc_version<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let version = String::deserialize(deserializer)?;
    if version != JSONRPC_VERSION {
        return Err(de::Error::custom(format!(
            "invalid JSON-RPC version: expected {JSONRPC_VERSION:?}, found {version:?}"
        )));
    }
    Ok(version)
}

/// JSON-RPC 2.0 request envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    /// Protocol version string (must be `"2.0"`).
    #[serde(deserialize_with = "deserialize_jsonrpc_version")]
    pub jsonrpc: String,
    /// Unique request identifier echoed in the response.
    pub id: RequestId,
    /// Target RPC method name.
    pub method: String,
    /// JSON method parameters.
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    /// Construct a new JSON-RPC 2.0 request.
    #[must_use]
    pub fn new(id: RequestId, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    /// Machine-readable error code.
    pub code: i32,
    /// Human-readable error message.
    pub message: String,
    /// Optional structured error details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Construct an error without additional payload data.
    #[must_use]
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Construct an error with structured payload data.
    #[must_use]
    pub fn with_data(code: i32, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }
}

/// JSON-RPC 2.0 response envelope.
///
/// Exactly one of `result` or `error` must be `Some` (enforced by all
/// constructors and during deserialization).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RpcResponse {
    /// Protocol version string (always `"2.0"`).
    pub jsonrpc: String,
    /// Request identifier echoed back, or `None` for parse/invalid-request errors.
    pub id: Option<RequestId>,
    /// Successful result payload when `error` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error object when `result` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

fn deserialize_present_error<'de, D>(deserializer: D) -> Result<Option<RpcError>, D::Error>
where
    D: Deserializer<'de>,
{
    RpcError::deserialize(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for RpcResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawRpcResponse {
            #[serde(deserialize_with = "deserialize_jsonrpc_version")]
            jsonrpc: String,
            #[serde(default)]
            id: Option<RequestId>,
            #[serde(default, deserialize_with = "deserialize_present_value")]
            result: Option<Value>,
            #[serde(default, deserialize_with = "deserialize_present_error")]
            error: Option<RpcError>,
        }

        let raw = RawRpcResponse::deserialize(deserializer)?;
        match (raw.result.is_some(), raw.error.is_some()) {
            (true, false) => {
                if raw.id.is_none() {
                    return Err(de::Error::custom(
                        "success response must include a non-null id",
                    ));
                }
                Ok(Self {
                    jsonrpc: raw.jsonrpc,
                    id: raw.id,
                    result: raw.result,
                    error: None,
                })
            }
            (false, true) => Ok(Self {
                jsonrpc: raw.jsonrpc,
                id: raw.id,
                result: None,
                error: raw.error,
            }),
            (true, true) => Err(de::Error::custom(
                "response must not contain both result and error",
            )),
            (false, false) => Err(de::Error::custom(
                "response must contain either result or error",
            )),
        }
    }
}

impl RpcResponse {
    /// Construct a successful JSON-RPC response from a JSON value.
    #[must_use]
    pub fn ok(id: RequestId, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    /// Serialize a typed payload into a successful JSON-RPC response.
    ///
    /// # Errors
    ///
    /// Returns an error if `result` cannot be serialized to a JSON value.
    pub fn try_ok<T: Serialize>(id: RequestId, result: &T) -> Result<Self, serde_json::Error> {
        Ok(Self::ok(id, serde_json::to_value(result)?))
    }

    /// Construct an error JSON-RPC response with an optional request ID.
    #[must_use]
    pub fn err(id: Option<RequestId>, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(error),
        }
    }

    /// Construct an error JSON-RPC response tied to a specific request ID.
    #[must_use]
    pub fn error_for(id: RequestId, error: RpcError) -> Self {
        Self::err(Some(id), error)
    }
}

/// JSON-RPC 2.0 notification envelope (no `id`, no response expected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcNotification {
    /// Protocol version string (always `"2.0"`).
    #[serde(deserialize_with = "deserialize_jsonrpc_version")]
    pub jsonrpc: String,
    /// Notification method name.
    pub method: String,
    /// JSON notification parameters.
    #[serde(default)]
    pub params: Value,
}

impl RpcNotification {
    /// Construct a new JSON-RPC 2.0 notification from a JSON value.
    #[must_use]
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.into(),
            params,
        }
    }

    /// Serialize a typed payload into a new JSON-RPC 2.0 notification.
    ///
    /// # Errors
    ///
    /// Returns an error if `params` cannot be serialized to a JSON value.
    pub fn try_new<T: Serialize>(
        method: impl Into<String>,
        params: &T,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::new(method, serde_json::to_value(params)?))
    }
}

/// Parsed incoming NDJSON message from the client.
#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    /// Request expecting a matching [`RpcResponse`].
    Request(RpcRequest),
    /// Fire-and-forget notification with no response.
    Notification(RpcNotification),
}

impl IncomingMessage {
    /// Parse a single NDJSON line into a validated JSON-RPC request or notification.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidJson`] for malformed JSON syntax, and
    /// [`ProtocolError::MissingField`], [`ProtocolError::InvalidVersion`], or
    /// [`ProtocolError::InvalidMessage`] for structurally invalid JSON-RPC 2.0 envelopes.
    pub fn parse_line(line: &str) -> Result<Self, ProtocolError> {
        let value: Value = serde_json::from_str(line)?;
        let Value::Object(mut object) = value else {
            return Err(ProtocolError::InvalidMessage(
                "expected a JSON object".to_owned(),
            ));
        };

        let Some(version_val) = object.remove("jsonrpc") else {
            return Err(ProtocolError::MissingField("jsonrpc"));
        };
        let Value::String(version) = version_val else {
            return Err(ProtocolError::InvalidMessage(
                "jsonrpc field must be a string".to_owned(),
            ));
        };
        if version != JSONRPC_VERSION {
            return Err(ProtocolError::InvalidVersion {
                expected: JSONRPC_VERSION,
                found: version,
            });
        }

        let Some(method_val) = object.remove("method") else {
            return Err(ProtocolError::MissingField("method"));
        };
        let Value::String(method) = method_val else {
            return Err(ProtocolError::InvalidMessage(
                "method field must be a string".to_owned(),
            ));
        };
        if method.is_empty() {
            return Err(ProtocolError::InvalidMessage(
                "method field must not be empty".to_owned(),
            ));
        }

        let params = object.remove("params").unwrap_or(Value::Null);
        if !matches!(params, Value::Null | Value::Object(_) | Value::Array(_)) {
            return Err(ProtocolError::InvalidMessage(
                "params field must be an object, array, or null".to_owned(),
            ));
        }

        match object.remove("id") {
            None => Ok(Self::Notification(RpcNotification {
                jsonrpc: version,
                method,
                params,
            })),
            Some(Value::Null) => Err(ProtocolError::InvalidMessage(
                "id field must not be null".to_owned(),
            )),
            Some(Value::Number(num)) => {
                let Some(id) = num.as_i64() else {
                    return Err(ProtocolError::InvalidMessage(
                        "id number must be a signed 64-bit integer".to_owned(),
                    ));
                };
                Ok(Self::Request(RpcRequest {
                    jsonrpc: version,
                    id: RequestId::Number(id),
                    method,
                    params,
                }))
            }
            Some(Value::String(id)) => Ok(Self::Request(RpcRequest {
                jsonrpc: version,
                id: RequestId::String(id),
                method,
                params,
            })),
            Some(_) => Err(ProtocolError::InvalidMessage(
                "id field must be an integer or string".to_owned(),
            )),
        }
    }
}

/// Parameters for the `$/cancelRequest` notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelParams {
    /// Request identifier to cancel.
    pub id: RequestId,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_line_handles_requests_notifications_and_rejects_invalid_envelopes() {
        let num_req = IncomingMessage::parse_line(
            r#"{"jsonrpc":"2.0","id":7,"method":"system/ping","params":{}}"#,
        )
        .expect("numeric request should parse");
        assert_eq!(
            num_req,
            IncomingMessage::Request(RpcRequest::new(
                RequestId::Number(7),
                methods::SYSTEM_PING,
                json!({}),
            )),
            "numeric ID request should match"
        );

        let str_req =
            IncomingMessage::parse_line(r#"{"jsonrpc":"2.0","id":"req-1","method":"cache/clear"}"#)
                .expect("string request without params should parse");
        assert_eq!(
            str_req,
            IncomingMessage::Request(RpcRequest::new(
                RequestId::String("req-1".to_owned()),
                methods::CACHE_CLEAR,
                Value::Null,
            )),
            "missing params should default to Value::Null"
        );

        let notif = IncomingMessage::parse_line(
            r#"{"jsonrpc":"2.0","method":"doc/close","params":{"uri":"file:///a.rs"}}"#,
        )
        .expect("notification should parse");
        assert_eq!(
            notif,
            IncomingMessage::Notification(RpcNotification::new(
                methods::DOC_CLOSE,
                json!({"uri": "file:///a.rs"}),
            )),
            "message without id must parse as notification"
        );

        for invalid in [
            "not json",
            "[]",
            r#"{"method":"system/ping"}"#,
            r#"{"jsonrpc":"1.0","id":1,"method":"system/ping"}"#,
            r#"{"jsonrpc":2,"method":"m"}"#,
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","method":123}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":""}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"system/ping","params":"bad"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"system/ping","params":42}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"system/ping","params":true}"#,
            r#"{"jsonrpc":"2.0","id":null,"method":"system/ping"}"#,
            r#"{"jsonrpc":"2.0","id":1.5,"method":"system/ping"}"#,
            r#"{"jsonrpc":"2.0","id":18446744073709551615,"method":"system/ping"}"#,
            r#"{"jsonrpc":"2.0","id":true,"method":"system/ping"}"#,
            r#"{"jsonrpc":"2.0","id":[1],"method":"m"}"#,
        ] {
            assert!(
                IncomingMessage::parse_line(invalid).is_err(),
                "invalid envelope must be rejected: {invalid}"
            );
        }

        let neg_req =
            IncomingMessage::parse_line(r#"{"jsonrpc":"2.0","id":-5,"method":"system/ping"}"#)
                .expect("negative integer id should parse");
        assert_eq!(
            neg_req,
            IncomingMessage::Request(RpcRequest::new(
                RequestId::Number(-5),
                methods::SYSTEM_PING,
                Value::Null,
            )),
            "negative i64 request ID preserved"
        );
        let arr_params = IncomingMessage::parse_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"system/ping","params":[1,2]}"#,
        )
        .expect("array params should parse");
        assert!(
            matches!(arr_params, IncomingMessage::Request(_)),
            "array params accepted"
        );

        assert!(
            matches!(
                IncomingMessage::parse_line(r#"{"jsonrpc":"1.0","id":1,"method":"system/ping"}"#),
                Err(ProtocolError::InvalidVersion { .. })
            ),
            "wrong jsonrpc version must return InvalidVersion"
        );
        assert!(
            matches!(
                IncomingMessage::parse_line(r#"{"jsonrpc":"2.0", invalid"#),
                Err(ProtocolError::InvalidJson(_))
            ),
            "malformed JSON must return InvalidJson"
        );
    }

    #[test]
    fn rpc_request_and_notification_reject_wrong_jsonrpc_version() {
        assert!(
            serde_json::from_str::<RpcRequest>(
                r#"{"jsonrpc":"1.0","id":1,"method":"system/ping"}"#
            )
            .is_err(),
            "RpcRequest must reject jsonrpc != 2.0"
        );
        assert!(
            serde_json::from_str::<RpcNotification>(r#"{"jsonrpc":"1.0","method":"doc/close"}"#)
                .is_err(),
            "RpcNotification must reject jsonrpc != 2.0"
        );
    }

    #[test]
    fn rpc_response_deserialization_enforces_result_error_xor_and_version() {
        let ok_null: RpcResponse =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"result":null}"#)
                .expect("explicit null result is valid JSON-RPC 2.0");
        assert_eq!(
            ok_null.result,
            Some(Value::Null),
            "explicit null result must deserialize as Some(Value::Null)"
        );

        let err_resp: RpcResponse = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":"x","error":{"code":-32600,"message":"bad"}}"#,
        )
        .expect("valid error response should parse");
        assert_eq!(
            err_resp.error.as_ref().map(|e| e.code),
            Some(-32600),
            "error code should round-trip"
        );

        let err_null_id: RpcResponse = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse"}}"#,
        )
        .expect("error response may carry null id");
        assert!(err_null_id.id.is_none(), "error response preserves null id");

        for invalid in [
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#,
            r#"{"jsonrpc":"2.0","result":{}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-1,"message":"both"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":null}"#,
            r#"{"jsonrpc":"1.0","id":1,"result":{}}"#,
        ] {
            assert!(
                serde_json::from_str::<RpcResponse>(invalid).is_err(),
                "malformed RpcResponse must fail deserialization: {invalid}"
            );
        }

        assert_eq!(
            RequestId::Number(42).to_string(),
            "42",
            "numeric RequestId Display"
        );
        assert_eq!(
            RequestId::String("abc".to_owned()).to_string(),
            "abc",
            "string RequestId Display"
        );
    }
}
