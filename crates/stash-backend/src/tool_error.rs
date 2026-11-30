//! The kind of a tool result that says that it failed (`isError`). MCP gives
//! such a result no code, so the kind comes from the text formats of the
//! servers that Stash meets. A text that no rule matches is `Other`. The server
//! controls the text, so no rule can panic on it.
//! See `docs/design/decisions.md#a-tool-error-gets-its-kind-only-from-a-known-text-format`.

use aws_smithy_schema::error_envelope::sanitize_error_code;
use serde_json::Value;

use crate::error::BackendErrorKind;
use crate::jsonrpc;
use crate::tools::ToolOutput;

/// An AgentCore Gateway checked the input against the schema of the tool.
const GATEWAY_VALIDATION: &str = "ValidationException - Parameter validation failed";

/// An HTTP target of a Gateway (OpenAPI, API Gateway) answered with a status
/// that is not a success: a 5xx, or in DEBUG mode also a 4xx.
const GATEWAY_HTTP_STATUS: [&str; 2] = [
    "Server error: API request failed with status: ",
    "Client error: API request failed with status: ",
];

const GATEWAY_HTTP_PREFIXES: [&str; 2] = [
    "TargetAdapterServiceException - ",
    "OpenAPIClientException - ",
];
const GATEWAY_HTTP_REQUEST: &str = "Error executing HTTP request for ";

/// A target of a Gateway failed. An AWS API target (Smithy) puts a JSON object
/// after it, and a connector target (web search, AWS Marketplace) a sentence.
const GATEWAY_DEPENDENCY: &str = "DependencyFailedException - ";

/// The service behind a connector target refused the input. The phrase ends
/// the first clause: `The <name> tool received an invalid request: ...`.
const CONNECTOR_INVALID: &str = " received an invalid request:";

/// The execution role of the Gateway cannot call the service of a connector.
const CONNECTOR_DENIED: &str = "Access denied.";

/// The official TypeScript MCP SDK puts a JSON-RPC error of a tool in its text.
const MCP_SDK_ERROR: &str = "MCP error ";

/// A server that names the HTTP status that it got from the service behind it,
/// as `Status: NNN, Error response body: ...`.
const UPSTREAM_STATUS: &str = "Status: ";
const UPSTREAM_BODY: &str = ", Error response body:";

impl ToolOutput {
    /// The kind of the failure that this result reports, from its first text
    /// block. The rules that match the start of the text run first: they name
    /// the format, so a phrase that the text quotes cannot override them. A
    /// result that no rule matches is `Other`.
    pub fn flagged_kind(&self) -> BackendErrorKind {
        let Some(text) = self.first_text() else {
            return BackendErrorKind::Other;
        };
        gateway_validation(text)
            .or_else(|| gateway_dependency(text))
            .or_else(|| mcp_sdk_error(text))
            .or_else(|| gateway_http_status(text))
            .or_else(|| upstream_status(text))
            .unwrap_or(BackendErrorKind::Other)
    }
}

fn gateway_validation(text: &str) -> Option<BackendErrorKind> {
    text.starts_with(GATEWAY_VALIDATION)
        .then_some(BackendErrorKind::Validation)
}

/// The status phrase counts only where a Gateway writes it, so a text that
/// quotes the phrase does not get its status.
fn gateway_http_status(text: &str) -> Option<BackendErrorKind> {
    let rest = GATEWAY_HTTP_PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .and_then(|rest| rest.strip_prefix(GATEWAY_HTTP_REQUEST))
        .and_then(|rest| rest.split_once(": ").map(|(_, rest)| rest))
        .unwrap_or(text);
    GATEWAY_HTTP_STATUS
        .iter()
        .find_map(|phrase| rest.strip_prefix(phrase))
        .and_then(status)
        .map(BackendErrorKind::of_status)
}

/// The failure of a target of a Gateway: the JSON of an AWS API target, or the
/// text of a connector target such as web search. The prefix names the format,
/// so a text that no part of the rule knows is `Other`.
fn gateway_dependency(text: &str) -> Option<BackendErrorKind> {
    let rest = text.strip_prefix(GATEWAY_DEPENDENCY)?;
    let kind = match serde_json::from_str::<Value>(rest) {
        Ok(failure) => aws_api_failure(&failure),
        Err(_) => connector_failure(rest),
    };
    Some(kind.unwrap_or(BackendErrorKind::Other))
}

/// The kind of the AWS exception in `errorType`, else of `statusCode`. The name
/// is trimmed as the SDK trims it: `<namespace>#<name>:<url>` gives `<name>`.
/// DynamoDB sends `AccessDeniedException` with the status 400, so the exception
/// comes first. An unknown exception with a bare 400 has no kind: a knowledge
/// base sends `UnknownError` and 400 for its own failures too.
fn aws_api_failure(failure: &Value) -> Option<BackendErrorKind> {
    let named = failure
        .get("errorType")
        .and_then(Value::as_str)
        .map(sanitize_error_code)
        .and_then(BackendErrorKind::of_aws_code);
    if named.is_some() {
        return named;
    }
    match u16::try_from(failure.get("statusCode")?.as_u64()?).ok()? {
        400 => None,
        status => Some(BackendErrorKind::of_status(status)),
    }
}

fn connector_failure(text: &str) -> Option<BackendErrorKind> {
    let refused = text
        .split_once(CONNECTOR_INVALID)
        .is_some_and(|(subject, _)| {
            subject.starts_with("The ")
                && subject.ends_with(" tool")
                && !subject.contains(['.', ':'])
        });
    if refused {
        Some(BackendErrorKind::Validation)
    } else if text.starts_with(CONNECTOR_DENIED) {
        Some(BackendErrorKind::AccessDenied)
    } else {
        None
    }
}

/// The kind of the JSON-RPC code after the prefix. The prefix names the
/// format, so a code that cannot be read is `Other`.
fn mcp_sdk_error(text: &str) -> Option<BackendErrorKind> {
    let rest = text.strip_prefix(MCP_SDK_ERROR)?;
    let code = rest.split_once(':').and_then(|(code, _)| code.parse().ok());
    Some(code.map_or(BackendErrorKind::Other, |code| jsonrpc::kind_of(code, None)))
}

fn upstream_status(text: &str) -> Option<BackendErrorKind> {
    text.match_indices(UPSTREAM_STATUS).find_map(|(at, _)| {
        let rest = text.get(at + UPSTREAM_STATUS.len()..)?;
        let code = status(rest)?;
        rest.get(3..)?
            .starts_with(UPSTREAM_BODY)
            .then(|| BackendErrorKind::of_status(code))
    })
}

/// The HTTP status at the start of `text`: three digits and no fourth.
fn status(text: &str) -> Option<u16> {
    let digits = text.get(..3)?;
    let more = text.as_bytes().get(3).is_some_and(u8::is_ascii_digit);
    if more || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The first text block of real answers: of an AgentCore Gateway in its
    /// default and its DEBUG mode, of the TypeScript MCP server `everything`, and
    /// of a server that names the status of its upstream service. Resource names
    /// and accounts are neutral.
    const GATEWAY_MISSING_FIELDS: &str = "ValidationException - Parameter validation failed: \
        Invalid request parameters:\n- Missing required field(s): 'count'";
    const API_GATEWAY_503: &str = r#"TargetAdapterServiceException - Error executing HTTP request for e532ae03-6e82-4578-9b89-e7dee36083c5: Server error: API request failed with status: 503 - {"__type":"SimulatedException503","message":"simulated HTTP 503 from the downstream API"}"#;
    const OPENAPI_500: &str = r#"OpenAPIClientException - Error executing HTTP request for 3cd0dc18-3430-4ee0-b221-42f31dc55492: Server error: API request failed with status: 500 - {"__type":"SimulatedException500","message":"simulated HTTP 500 from the downstream API"}"#;
    const DEBUG_404: &str = r#"Client error: API request failed with status: 404 - {"__type":"SimulatedException404","message":"simulated HTTP 404 from the downstream API"}"#;
    const DYNAMODB_DENIED: &str = r#"DependencyFailedException - {"errorType":"com.amazon.coral.service#AccessDeniedException","errorMessage":"User: arn:aws:sts::123456789012:assumed-role/example-gateway-role/gateway-session-invocation is not authorized to perform: dynamodb:DeleteTable","statusCode":400,"service":"dynamodb","operation":"DeleteTable"}"#;
    const DYNAMODB_MISSING: &str = r#"DependencyFailedException - {"errorType":"com.amazonaws.dynamodb.v20120810#ResourceNotFoundException","errorMessage":"Requested resource not found: Table: example-missing-table not found","statusCode":400,"service":"dynamodb","operation":"DescribeTable"}"#;
    /// Not captured: the shape of `DYNAMODB_MISSING` with the DynamoDB throttle.
    const DYNAMODB_THROUGHPUT: &str = r#"DependencyFailedException - {"errorType":"com.amazonaws.dynamodb.v20120810#ProvisionedThroughputExceededException","statusCode":400,"service":"dynamodb","operation":"Query"}"#;
    const KB_DENIED: &str = r#"DependencyFailedException - {"errorType":"UnknownError","errorMessage":"User: arn:aws:sts::123456789012:assumed-role/example-gateway-role/gateway-session-invocation is not authorized to perform: bedrock:Retrieve","statusCode":403,"service":"bedrock","operation":"Retrieve"}"#;
    const KB_EMPTY_TEXT: &str = r#"DependencyFailedException - {"errorType":"UnknownError","errorMessage":"Query text must not be blank when no image is provided.","statusCode":400,"service":"bedrock","operation":"Retrieve"}"#;
    const WEB_SEARCH_EMPTY_QUERY: &str = "DependencyFailedException - The web search tool \
        received an invalid request: 1 validation error detected: Value at 'query' failed to \
        satisfy constraint: Member must have length greater than or equal to 1";
    const MARKETPLACE_DENIED: &str = "DependencyFailedException - Access denied. The execution \
        role needs aws-marketplace:SearchListings.";
    const SDK_BAD_TYPE: &str = "MCP error -32602: Input validation error: Invalid arguments for \
        tool get-sum: Invalid input: expected number, received string at a";
    const UPSTREAM_400: &str = r#"{"content":{"status":"error","error":"Failed to search code semantically. Status: 400, Error response body: {\n  \"__type\": \"com.example.search#InvalidQueryException\"\n}"}}"#;

    fn output(result: Value) -> ToolOutput {
        serde_json::from_value(result).unwrap()
    }

    fn flagged(text: &str) -> BackendErrorKind {
        output(json!({ "content": [{ "type": "text", "text": text }], "isError": true }))
            .flagged_kind()
    }

    #[test]
    fn each_known_text_format_gives_its_kind() {
        for (text, kind) in [
            (GATEWAY_MISSING_FIELDS, BackendErrorKind::Validation),
            (API_GATEWAY_503, BackendErrorKind::Unavailable),
            (OPENAPI_500, BackendErrorKind::Unavailable),
            (DEBUG_404, BackendErrorKind::NotFound),
            (WEB_SEARCH_EMPTY_QUERY, BackendErrorKind::Validation),
            (MARKETPLACE_DENIED, BackendErrorKind::AccessDenied),
            (SDK_BAD_TYPE, BackendErrorKind::Validation),
            (UPSTREAM_400, BackendErrorKind::Validation),
        ] {
            assert_eq!(flagged(text), kind, "{text}");
        }
    }

    #[test]
    fn an_aws_api_target_gives_the_kind_of_a_known_exception_else_of_a_status_that_is_not_a_bare_400()
     {
        for (text, kind) in [
            (DYNAMODB_MISSING, BackendErrorKind::NotFound),
            (DYNAMODB_DENIED, BackendErrorKind::AccessDenied),
            (DYNAMODB_THROUGHPUT, BackendErrorKind::Throttled),
            (KB_DENIED, BackendErrorKind::AccessDenied),
            (KB_EMPTY_TEXT, BackendErrorKind::Other),
            (
                r#"DependencyFailedException - {"errorType":"UnknownError","statusCode":200}"#,
                BackendErrorKind::Other,
            ),
            (
                r#"DependencyFailedException - {"errorType":"UnknownError"}"#,
                BackendErrorKind::Other,
            ),
            (
                r#"DependencyFailedException - {"errorType":"com.amazon.coral.validate#ValidationException:http://example.com/coral/com.amazon.coral.validate/","statusCode":500}"#,
                BackendErrorKind::Validation,
            ),
        ] {
            assert_eq!(flagged(text), kind, "{text}");
        }
    }

    #[test]
    fn a_text_that_no_rule_matches_is_other() {
        for text in [
            "An internal error occurred. Please retry later.",
            "Status: 503 ServiceUnavailable (simulated)",
            "MCP error -32001: Request timed out",
            "MCP error -32603: Client error: API request failed with status: 401 - x",
            "MCP error \u{fffd}:",
            "API request failed with status: 404",
            "Request failed: Server error: API request failed with status: 503 - x",
            "TargetAdapterServiceException - Upstream: Server error: API request failed with status: 503 - x",
            "Server error: API request failed with status: 4000",
            "Status: 40, Error response body:",
            "DependencyFailedException - The web search tool timed out. Status: 503, Error response body: {}",
            "DependencyFailedException - Upstream said: The x tool received an invalid request: y",
            "DependencyFailedException - The x tool failed. The y tool received an invalid request: z",
            "DependencyFailedException - Our x tool received an invalid request: z",
            "DependencyFailedException - The request received an invalid request: z",
            "",
        ] {
            assert_eq!(flagged(text), BackendErrorKind::Other, "{text}");
        }
        let image = json!({ "type": "image", "data": "", "mimeType": "image/png" });
        let no_text = output(json!({ "content": [image], "isError": true }));
        assert_eq!(no_text.flagged_kind(), BackendErrorKind::Other);
        let second = output(json!({
            "content": [image, { "type": "text", "text": "fetch failed" }, { "type": "text", "text": DEBUG_404 }],
            "isError": true
        }));
        assert_eq!(
            second.flagged_kind(),
            BackendErrorKind::Other,
            "only the first text block counts"
        );
    }
}
