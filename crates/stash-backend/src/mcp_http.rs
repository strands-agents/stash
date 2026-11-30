//! One MCP session over Streamable HTTP. Each request is a `POST` of one
//! JSON-RPC message, and its answer is JSON or an event stream. The client
//! opens no stream of its own (`GET`), so it gets no message that is not a
//! response.
//!
//! shortcut: the client reads an event stream to its end, so a server that
//! keeps the stream open after its response fails the call at the timeout;
//! read the stream as it arrives when a server needs it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::Method;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};

use crate::error::{BackendError, BackendErrorKind, Result};
use crate::jsonrpc::{self, RpcError};
use crate::observe::rpc_outcome;
use crate::rest::{Answer, Reading, RestClient};

const SESSION_HEADER: &str = "mcp-session-id";

/// What one `initialize` over HTTP agreed with the server.
pub(crate) struct HttpSession {
    rest: Arc<RestClient>,
    /// The `Mcp-Session-Id` that the server gave, if it gave one.
    id: Option<String>,
    /// The `MCP-Protocol-Version` header: the version that the server chose.
    version: String,
    next_id: AtomicU64,
}

impl HttpSession {
    /// Sends `initialize` with `params`, and asks for `version`.
    pub(crate) async fn open(
        rest: Arc<RestClient>,
        version: &str,
        params: Value,
    ) -> Result<(Self, Value), RpcError> {
        let mut session = HttpSession {
            rest,
            id: None,
            version: version.to_string(),
            next_id: AtomicU64::new(1),
        };
        let (result, id) = session
            .send("initialize", Some(params), usize::MAX, None)
            .await?;
        session.id = id;
        if let Some(chosen) = result.get("protocolVersion").and_then(Value::as_str) {
            session.version = chosen.to_string();
        }
        Ok((session, result))
    }

    /// A `wait` replaces the timeout of the client for this request.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        max_bytes: usize,
        wait: Option<Duration>,
    ) -> Result<Value, RpcError> {
        Ok(self.send(method, params, max_bytes, wait).await?.0)
    }

    pub(crate) async fn notify(&self, method: &str) -> Result<(), RpcError> {
        let notice = jsonrpc::message(None, method, None);
        self.post(&notice, Reading::whole()).await.map(|_| ())
    }

    /// Sends one request, and returns its `result` and the `Mcp-Session-Id`
    /// of the answer.
    async fn send(
        &self,
        method: &str,
        params: Option<Value>,
        max_bytes: usize,
        wait: Option<Duration>,
    ) -> Result<(Value, Option<String>), RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = jsonrpc::message(Some(id), method, params);
        // The judge reads the body once, and `send` takes what it read. A body
        // that is not a JSON-RPC response ends the span as malformed.
        let mut parsed = None;
        let mut judge = |answer: &Answer| {
            let envelope = response_to(answer, id, method);
            let outcome = match &envelope {
                Ok(envelope) => rpc_outcome(envelope),
                Err(_) => Some(BackendErrorKind::Malformed.label()),
            };
            parsed = Some(envelope);
            outcome
        };
        let reading = Reading {
            max_bytes,
            wait,
            judge: Some(&mut judge),
        };
        let answer = self.post(&message, reading).await?;
        let session_id = answer.header(SESSION_HEADER).map(str::to_string);
        let envelope = parsed
            .unwrap_or_else(|| response_to(&answer, id, method))
            .map_err(RpcError::Failed)?;
        Ok((jsonrpc::result(envelope)?, session_id))
    }

    /// Posts one message with the session's headers. A status that is not 2xx
    /// fails. A 404 for the session that the server gave is `NotSent`: the
    /// server forgot the session, so it did not run the request. A connection
    /// that could not be opened is `NotSent` too: nothing left.
    async fn post(&self, message: &Value, reading: Reading<'_>) -> Result<Answer, RpcError> {
        let mut headers = vec![
            (ACCEPT.as_str(), "application/json, text/event-stream"),
            ("mcp-protocol-version", self.version.as_str()),
        ];
        if let Some(id) = self.id.as_deref() {
            headers.push((SESSION_HEADER, id));
        }
        let answer = self
            .rest
            .exchange(
                Method::POST,
                self.rest.url().clone(),
                &headers,
                Some(message),
                reading,
            )
            .await
            .map_err(|error| {
                if error.unsent() {
                    RpcError::NotSent(error)
                } else {
                    RpcError::Failed(error)
                }
            })?;
        if let Some(error) = answer.error() {
            return Err(
                if error.kind == BackendErrorKind::NotFound && self.id.is_some() {
                    RpcError::NotSent(error)
                } else {
                    RpcError::Failed(error)
                },
            );
        }
        Ok(answer)
    }
}

/// The JSON-RPC response in `answer`: its JSON body, or the message with the
/// request's `id` in its event stream, which can hold other messages.
fn response_to(answer: &Answer, id: u64, method: &str) -> Result<Value> {
    let streamed = answer
        .header(CONTENT_TYPE.as_str())
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    let id = json!(id);
    if streamed {
        // shortcut: a request or a notice from the server in the stream is
        // skipped, so a tool that needs sampling or elicitation fails; answer
        // them when a source needs it.
        return stream_messages(&answer.body)
            .into_iter()
            .find(|message| {
                message.get("id") == Some(&id)
                    && (message.get("result").is_some() || message.get("error").is_some())
            })
            .ok_or_else(|| {
                BackendError::malformed(format!("{method}: the stream has no response"))
            });
    }
    serde_json::from_str(&answer.body)
        .map_err(|e| BackendError::malformed(format!("{method}: the response is not JSON: {e}")))
}

/// The JSON of each event in a `text/event-stream` body. An event's data lines
/// join with a newline. An event that is not JSON, such as a keep-alive, is
/// skipped.
fn stream_messages(body: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut data = String::new();
    for line in body.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Ok(message) = serde_json::from_str(&data) {
                messages.push(message);
            }
            data.clear();
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_joins_its_data_lines_and_a_keep_alive_is_skipped() {
        let body = ": keep-alive\r\n\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata: not json\n\n";
        assert_eq!(stream_messages(body), [json!({ "a": 1 })]);
    }

    #[tokio::test]
    async fn a_message_whose_connect_failed_is_not_sent() {
        // Nothing listens on the port once its listener is gone.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let rest = RestClient::new(
            &format!("http://127.0.0.1:{port}"),
            crate::Auth::Anonymous,
            Duration::from_secs(5),
        )
        .unwrap();
        let opened = HttpSession::open(Arc::new(rest), "2025-06-18", serde_json::json!({})).await;
        assert!(
            matches!(opened, Err(RpcError::NotSent(_))),
            "a message whose connection could not be opened did not reach the server"
        );
    }
}
