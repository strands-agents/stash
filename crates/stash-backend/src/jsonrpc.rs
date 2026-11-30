//! The JSON-RPC 2.0 messages that a client sends, and why one request has no
//! result. Each wire uses them: an MCP server over HTTP or stdio, and a plugin.

use serde_json::{Map, Value, json};

use crate::error::{BackendError, BackendErrorKind, one_line};

/// JSON-RPC's "method not found".
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC's "invalid params".
const INVALID_PARAMS: i64 = -32602;

/// Why a request has no `result`.
#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    /// The server did not run it: it did not reach the server, or the server
    /// forgot the session. It can go to a new session.
    #[error(transparent)]
    NotSent(BackendError),
    /// It reached a local server before the server exited, so the server may
    /// have run it.
    #[error(transparent)]
    Lost(BackendError),
    /// Any other failure, such as a timeout or an answer over the size cap.
    #[error(transparent)]
    Failed(BackendError),
    /// The server answered with a JSON-RPC error.
    #[error("JSON-RPC error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
}

impl RpcError {
    /// The error of the request `method`. A JSON-RPC error gets the kind of
    /// [`kind_of`], and keeps the server's message whole, on one line, so that
    /// the server cannot write a line of its own into the log.
    pub fn into_backend_error(self, method: &str) -> BackendError {
        match self {
            RpcError::NotSent(error) | RpcError::Lost(error) | RpcError::Failed(error) => error,
            RpcError::Rpc {
                code,
                message,
                data,
            } => BackendError::new(kind_of(code, data.as_ref())).with_code(format!(
                "{method}: JSON-RPC error {code}: {}",
                one_line(&message)
            )),
        }
    }
}

/// The kind of a JSON-RPC error: the kind that `data.kind` names, as a plugin
/// sends it; else a method or parameters that the server refuses are the
/// caller's mistake, and any other code is the server's failure.
pub(crate) fn kind_of(code: i64, data: Option<&Value>) -> BackendErrorKind {
    let named = data
        .and_then(|data| data.get("kind"))
        .and_then(Value::as_str)
        .and_then(BackendErrorKind::from_label);
    named.unwrap_or(match code {
        METHOD_NOT_FOUND => BackendErrorKind::Unsupported,
        INVALID_PARAMS => BackendErrorKind::Validation,
        _ => BackendErrorKind::Other,
    })
}

/// A request with `id`, or a notification when `id` is `None`.
pub(crate) fn message(id: Option<u64>, method: &str, params: Option<Value>) -> Value {
    let mut message = Map::new();
    message.insert("jsonrpc".into(), json!("2.0"));
    if let Some(id) = id {
        message.insert("id".into(), json!(id));
    }
    message.insert("method".into(), json!(method));
    if let Some(params) = params {
        message.insert("params".into(), params);
    }
    Value::Object(message)
}

pub(crate) fn result(mut response: Value) -> Result<Value, RpcError> {
    if let Some(error) = response.get_mut("error").map(Value::take) {
        return Err(RpcError::Rpc {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message")
                .to_string(),
            data: error.get("data").cloned(),
        });
    }
    Ok(response
        .get_mut("result")
        .map(Value::take)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(code: i64, message: &str, data: Option<Value>) -> RpcError {
        RpcError::Rpc {
            code,
            message: message.to_string(),
            data,
        }
    }

    #[test]
    fn a_json_rpc_error_gets_the_kind_that_data_names_else_the_kind_of_its_code() {
        let kind = |error: RpcError| error.into_backend_error("get").kind;
        let named = Some(json!({ "kind": "access_denied" }));
        assert_eq!(
            kind(rpc(-32000, "no", named)),
            BackendErrorKind::AccessDenied
        );
        let unknown = Some(json!({ "kind": "nonsense" }));
        assert_eq!(
            kind(rpc(-32601, "no", unknown)),
            BackendErrorKind::Unsupported
        );
        assert_eq!(kind(rpc(-32602, "no", None)), BackendErrorKind::Validation);
        assert_eq!(kind(rpc(-32603, "no", None)), BackendErrorKind::Other);
    }

    #[test]
    fn a_json_rpc_error_names_the_method_and_the_code_and_keeps_its_message_on_one_line() {
        let error = rpc(-32000, "refused\nforged line", None).into_backend_error("get");
        let text = error.code.unwrap_or_default();
        assert!(
            text.starts_with("get: JSON-RPC error -32000: refused"),
            "{text}"
        );
        assert!(!text.contains('\n'), "{text}");
    }
}
