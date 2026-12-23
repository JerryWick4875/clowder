//! ACP v1 NDJSON/JSON-RPC wire helpers (#97).
//!
//! The helpers here are deliberately transport-only: they parse and build
//! JSON-RPC 2.0 frames, enforce the ACP frame boundary observed by V07
//! (52,428,801 bytes including the trailing newline), and classify malformed
//! or non-object frames as safe `Incomplete` failures. They never log or
//! format raw frame payloads, stderr, session ids or credentials.

use std::fmt;

use serde_json::{Value, json};

/// ACP protocol version supported by this client.
pub const ACP_PROTOCOL_VERSION: u32 = 1;

/// Maximum accepted single NDJSON frame line in bytes, including the trailing
/// newline. V07 observed 52,428,801 bytes accepted and 52,428,802 bytes
/// rejected/terminating the upstream process.
pub const ACP_MAX_FRAME_BYTES: usize = 52_428_801;

/// Maximum frame payload (without the trailing newline) accepted by the
/// shared bounded frame reader. The reader accepts a line of
/// `max_frame_bytes + 1` bytes including its newline.
pub const ACP_MAX_FRAME_PAYLOAD_BYTES: usize = ACP_MAX_FRAME_BYTES - 1;

pub const JSONRPC_VERSION: &str = "2.0";
pub const RPC_METHOD_NOT_FOUND: i64 = -32601;
pub const RPC_INVALID_PARAMS: i64 = -32602;
pub const RPC_INTERNAL_ERROR: i64 = -32603;

/// Failure classes that the design maps to `Incomplete` (never success).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpIncompleteReason {
    FrameTooLarge,
    NonObjectFrame,
    MalformedFrame,
    ProtocolVersion,
}

impl AcpIncompleteReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::FrameTooLarge => "frame_too_large",
            Self::NonObjectFrame => "non_object_json",
            Self::MalformedFrame => "malformed_frame",
            Self::ProtocolVersion => "protocol_version",
        }
    }
}

impl fmt::Display for AcpIncompleteReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Sanitized JSON-RPC error detail. Raw upstream messages and data are never
/// retained, only these fixed classes needed for fail-closed mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcErrorDetail {
    NotFound,
    InvalidParams,
    UpdatePaused,
    Other,
}

/// Redacted ACP client failure. `Display` only emits fixed text, error codes
/// and fixed detail classes; no frame payload, stderr or native id crosses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpError {
    NotInitialized,
    UnknownMethod,
    InvalidParams(&'static str),
    Incomplete(AcpIncompleteReason),
    Protocol(&'static str),
    Rpc { code: i64, detail: RpcErrorDetail },
    Timeout,
    Closed,
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialized => {
                f.write_str("acp initialize is required before business requests")
            }
            Self::UnknownMethod => f.write_str("acp method is not supported"),
            Self::InvalidParams(detail) => {
                write!(f, "acp request parameters are invalid: {detail}")
            }
            Self::Incomplete(reason) => write!(f, "acp frame is incomplete: {reason}"),
            Self::Protocol(detail) => write!(f, "acp protocol error: {detail}"),
            Self::Rpc { code, detail } => write!(f, "acp json-rpc error {code} ({detail:?})"),
            Self::Timeout => f.write_str("acp request timed out"),
            Self::Closed => f.write_str("acp connection is closed"),
        }
    }
}

impl std::error::Error for AcpError {}

/// Decoded JSON-RPC message received from the ACP agent.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcMessage {
    Request {
        id: Value,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response {
        id: Value,
        result: Option<Value>,
        error: Option<Value>,
    },
}

fn valid_jsonrpc_id(id: &Value) -> bool {
    matches!(id, Value::String(_) | Value::Number(_) | Value::Null)
}

/// Parse one decoded JSON value as a JSON-RPC 2.0 message. Non-object values
/// and malformed envelopes are classified as safe `Incomplete` failures.
pub fn parse_frame(value: Value) -> Result<RpcMessage, AcpIncompleteReason> {
    let Value::Object(object) = value else {
        return Err(AcpIncompleteReason::NonObjectFrame);
    };
    match object.get("jsonrpc").and_then(Value::as_str) {
        Some(JSONRPC_VERSION) => {}
        _ => return Err(AcpIncompleteReason::ProtocolVersion),
    }
    if let Some(method_value) = object.get("method") {
        let Some(method) = method_value.as_str() else {
            return Err(AcpIncompleteReason::MalformedFrame);
        };
        if method.is_empty() || method.chars().any(char::is_control) {
            return Err(AcpIncompleteReason::MalformedFrame);
        }
        let params = object.get("params").cloned();
        if let Some(id) = object.get("id") {
            if !valid_jsonrpc_id(id) {
                return Err(AcpIncompleteReason::MalformedFrame);
            }
            return Ok(RpcMessage::Request {
                id: id.clone(),
                method: method.to_owned(),
                params,
            });
        }
        return Ok(RpcMessage::Notification {
            method: method.to_owned(),
            params,
        });
    }
    let Some(id) = object.get("id") else {
        return Err(AcpIncompleteReason::MalformedFrame);
    };
    if !valid_jsonrpc_id(id) {
        return Err(AcpIncompleteReason::MalformedFrame);
    }
    let result = object.get("result").cloned();
    let error = object.get("error").cloned();
    match (result, error) {
        (Some(result), None) => Ok(RpcMessage::Response {
            id: id.clone(),
            result: Some(result),
            error: None,
        }),
        (None, Some(error)) => {
            if !error.is_object() {
                return Err(AcpIncompleteReason::MalformedFrame);
            }
            Ok(RpcMessage::Response {
                id: id.clone(),
                result: None,
                error: Some(error),
            })
        }
        _ => Err(AcpIncompleteReason::MalformedFrame),
    }
}

/// Convert a JSON-RPC error object into a sanitized `AcpError`. Only fixed
/// detail classes are retained from `error.data.details`.
pub fn parse_rpc_error(error: &Value) -> AcpError {
    let code = error
        .get("code")
        .and_then(Value::as_i64)
        .unwrap_or(RPC_INTERNAL_ERROR);
    let detail = match error
        .pointer("/data/details")
        .and_then(Value::as_str)
        .or_else(|| error.get("message").and_then(Value::as_str))
    {
        Some("not_found") => RpcErrorDetail::NotFound,
        Some("invalid_params") => RpcErrorDetail::InvalidParams,
        Some("update_paused") => RpcErrorDetail::UpdatePaused,
        _ => RpcErrorDetail::Other,
    };
    AcpError::Rpc { code, detail }
}

fn frame_bytes(value: &Value) -> Result<Vec<u8>, AcpError> {
    let mut bytes =
        serde_json::to_vec(value).map_err(|_| AcpError::InvalidParams("frame serialization"))?;
    bytes.push(b'\n');
    if bytes.len() > ACP_MAX_FRAME_BYTES {
        return Err(AcpError::InvalidParams("outgoing frame exceeds acp limit"));
    }
    Ok(bytes)
}

pub fn request_frame(id: u64, method: &str, params: Option<Value>) -> Result<Vec<u8>, AcpError> {
    let mut message = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "method": method,
    });
    if let Some(params) = params
        && let Some(object) = message.as_object_mut()
    {
        object.insert("params".to_owned(), params);
    }
    frame_bytes(&message)
}

pub fn notification_frame(method: &str, params: Option<Value>) -> Result<Vec<u8>, AcpError> {
    let mut message = json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": method,
    });
    if let Some(params) = params
        && let Some(object) = message.as_object_mut()
    {
        object.insert("params".to_owned(), params);
    }
    frame_bytes(&message)
}

pub fn error_response_frame(
    id: &Value,
    code: i64,
    message: &'static str,
) -> Result<Vec<u8>, AcpError> {
    frame_bytes(&json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    }))
}

/// JSON-RPC result response for a server request the adapter answered
/// explicitly (#102 permission/question replies). Reuses `frame_bytes`, so the
/// same 52,428,801-byte outgoing limit and serialization checks apply.
pub fn result_response_frame(id: &Value, result: Value) -> Result<Vec<u8>, AcpError> {
    frame_bytes(&json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_limit_constants_match_v07() {
        assert_eq!(ACP_MAX_FRAME_BYTES, 52_428_801);
        assert_eq!(ACP_MAX_FRAME_PAYLOAD_BYTES, 52_428_800);
    }

    #[test]
    fn non_object_frames_are_incomplete_not_success() {
        for value in [json!("x"), json!(1), json!(null), json!(true), json!([])] {
            assert_eq!(parse_frame(value), Err(AcpIncompleteReason::NonObjectFrame));
        }
    }

    #[test]
    fn malformed_envelopes_are_incomplete() {
        assert_eq!(
            parse_frame(json!({"jsonrpc": "1.0", "id": 1, "result": {}})),
            Err(AcpIncompleteReason::ProtocolVersion)
        );
        assert_eq!(
            parse_frame(json!({"jsonrpc": "2.0", "result": {}})),
            Err(AcpIncompleteReason::MalformedFrame)
        );
        assert_eq!(
            parse_frame(json!({"jsonrpc": "2.0", "id": 1})),
            Err(AcpIncompleteReason::MalformedFrame)
        );
        assert_eq!(
            parse_frame(json!({"jsonrpc": "2.0", "id": 1, "result": {}, "error": {"code": 1}})),
            Err(AcpIncompleteReason::MalformedFrame)
        );
    }

    #[test]
    fn outgoing_frame_never_exceeds_limit() {
        let huge = "x".repeat(ACP_MAX_FRAME_BYTES);
        let error = request_frame(1, "session/new", Some(json!({"pad": huge}))).unwrap_err();
        assert!(matches!(error, AcpError::InvalidParams(_)));
    }

    #[test]
    fn result_response_frame_is_a_valid_envelope_and_bounded() {
        let bytes = result_response_frame(&json!(7), json!({"outcome": {"outcome": "selected"}}))
            .expect("small result frame");
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.ends_with('\n'));
        let value: Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(
            parse_frame(value),
            Ok(RpcMessage::Response {
                id: json!(7),
                result: Some(json!({"outcome": {"outcome": "selected"}})),
                error: None,
            })
        );
        let huge = "x".repeat(ACP_MAX_FRAME_BYTES);
        let error = result_response_frame(&json!(1), json!({"pad": huge})).unwrap_err();
        assert!(matches!(error, AcpError::InvalidParams(_)));
    }
}
