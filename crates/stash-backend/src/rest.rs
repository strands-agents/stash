//! JSON over HTTPS to one endpoint, with each request authenticated. A Gateway
//! target's REST paths use it directly, and [`McpClient`](crate::McpClient)
//! sends its JSON-RPC through it.
//!
//! ```text
//! POST /<target>/memories/{memoryId}/memoryRecords
//! ```

use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE, HOST, HeaderMap, HeaderName};
use reqwest::{Method, Url};
use serde_json::Value;
use tracing::Instrument;

use crate::auth::{Auth, secret_value};
use crate::config::{Headers, Secret};
use crate::error::{BackendError, BackendErrorKind, Result};
use crate::observe;

/// A judgment of an answer that the status cannot give: the label of the kind
/// that it stands for, or `None` for a plain success. An MCP server answers 200
/// to a JSON-RPC error.
pub(crate) type Judge<'a> = &'a mut (dyn FnMut(&Answer) -> Option<&'static str> + Send);

/// How `exchange` reads an answer.
pub(crate) struct Reading<'a> {
    /// The most bytes of the answer. A longer one is `Malformed`.
    pub(crate) max_bytes: usize,
    /// Replaces the timeout of the client for this request.
    pub(crate) wait: Option<Duration>,
    /// Decides how the `request` span ends for an answer with a 2xx status.
    pub(crate) judge: Option<Judge<'a>>,
}

impl Reading<'_> {
    /// The whole answer, within the timeout of the client, judged by its status.
    pub(crate) const fn whole() -> Self {
        Reading {
            max_bytes: usize::MAX,
            wait: None,
            judge: None,
        }
    }
}

/// What a refusal of a request with no credential says to do.
const NO_CREDENTIAL: &str = "this source sends no credential; add auth = { ... }";

/// The most bytes of the body of an answer that is not 2xx that the client
/// reads. The body becomes the text of the error, whole, so a large HTML page
/// from a proxy would otherwise fill `daemon.log` and the error of
/// `stash search`.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// The limit on opening the TCP connection of a request, over all the
/// addresses of its host. hyper-util divides it evenly across them, with no
/// least share, and goes on to the next address when one does not connect in
/// its share
/// (https://docs.rs/hyper-util/0.1/hyper_util/client/legacy/connect/struct.HttpConnector.html#method.set_connect_timeout).
/// Without it, a connect that gets no answer holds the request until the
/// request's own timeout, and the other addresses of a host with several are
/// never tried.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct RestClient {
    /// The base that each request path is added to.
    url: Url,
    /// The `host` header, which SigV4 signs, so it has the port too.
    host: String,
    auth: Auth,
    /// The configured headers of each request, read at each send.
    headers: Vec<(HeaderName, Secret)>,
    http: reqwest::Client,
}

impl RestClient {
    pub fn new(url: &str, auth: Auth, timeout: Duration) -> Result<Self> {
        Self::with_connect_timeout(url, auth, timeout, CONNECT_TIMEOUT)
    }

    /// A client whose connects are limited to `connect_timeout`, so that a
    /// test of the limit need not wait [`CONNECT_TIMEOUT`].
    fn with_connect_timeout(
        url: &str,
        auth: Auth,
        timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Self> {
        let url = endpoint_url(url).map_err(BackendError::malformed)?;

        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_string(),
        };
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(connect_timeout)
            .user_agent(format!(
                "stash/{} ({})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS
            ))
            .redirect(same_origin_redirects())
            .build()?;

        Ok(RestClient {
            url,
            host,
            auth,
            headers: Vec::new(),
            http,
        })
    }

    pub fn with_headers(mut self, headers: &Headers) -> Result<Self> {
        self.headers = headers
            .iter()
            .map(|(name, value)| {
                let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                    BackendError::validation().with_code(format!("{name:?} is not a header name"))
                })?;
                Ok((name, value.clone()))
            })
            .collect::<Result<_>>()?;
        Ok(self)
    }

    /// `GET path`.
    pub async fn get(&self, path: &str) -> Result<Value> {
        let accept = [(ACCEPT.as_str(), "application/json")];
        self.send(Method::GET, self.at(path), &accept, None).await
    }

    /// `POST path` with a JSON body.
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let accept = [(ACCEPT.as_str(), "application/json")];
        self.send(Method::POST, self.at(path), &accept, Some(body))
            .await
    }

    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    /// `path` below the base URL, which stays a prefix.
    fn at(&self, path: &str) -> Url {
        let mut url = self.url.clone();
        let base = self.url.path().trim_end_matches('/');
        let path = path.trim_start_matches('/');
        url.set_path(&format!("{base}/{path}"));
        url
    }

    /// Sends one request, and reads its JSON answer. An empty answer is
    /// `Null`.
    pub(crate) async fn send(
        &self,
        method: Method,
        url: Url,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let answer = self
            .exchange(method.clone(), url.clone(), headers, body, Reading::whole())
            .await?;
        if let Some(error) = answer.error() {
            return Err(error);
        }
        if answer.body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&answer.body).map_err(|e| {
            BackendError::malformed(format!(
                "{method} {url} answered with something other than JSON: {e}"
            ))
        })
    }

    /// Sends one request, and returns its answer of any status, unread. A
    /// `body` adds `content-type`, so an empty request signs no header that
    /// the service does not need. An answer longer than `max_bytes` is
    /// `Malformed`, and the client stops reading it at that size. The body of
    /// an answer that is not 2xx is cut at [`MAX_ERROR_BODY_BYTES`], with a
    /// note. A `wait` replaces the client's timeout for this request.
    pub(crate) async fn exchange(
        &self,
        method: Method,
        url: Url,
        headers: &[(&str, &str)],
        body: Option<&Value>,
        reading: Reading<'_>,
    ) -> Result<Answer> {
        let mut request = self
            .http
            .request(method.clone(), url.clone())
            .header(HOST, &self.host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        for (name, value) in &self.headers {
            request = request.header(name.clone(), secret_value(value, "", name.as_str())?);
        }
        if let Some(body) = body {
            let encoded = serde_json::to_vec(body).map_err(|e| {
                BackendError::malformed(format!("cannot encode a request body: {e}"))
            })?;
            request = request
                .header(CONTENT_TYPE, "application/json")
                .body(encoded);
        }
        if let Some(wait) = reading.wait {
            request = request.timeout(wait);
        }
        let mut request = request.build()?;
        self.auth.sign(&mut request).await?;

        // The request counts from here: the steps above fail before one leaves.
        let span = observe::request_span();
        let answer = self
            .read_answer(request, reading.max_bytes)
            .instrument(span.clone())
            .await;
        let outcome = match &answer {
            Ok(answer) => match answer.outcome() {
                "ok" => reading
                    .judge
                    .and_then(|judge| judge(answer))
                    .unwrap_or("ok"),
                failed => failed,
            },
            Err(error) => error.outcome(),
        };
        observe::finish(&span, outcome);
        answer
    }

    async fn read_answer(&self, request: reqwest::Request, max_bytes: usize) -> Result<Answer> {
        let mut response = self.http.execute(request).await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let failed = !(200..300).contains(&status);
        let mut bytes = Vec::new();
        let mut cut = false;
        while let Some(chunk) = response.chunk().await? {
            let room = MAX_ERROR_BODY_BYTES.saturating_sub(bytes.len());
            if failed && chunk.len() > room {
                bytes.extend_from_slice(chunk.get(..room).unwrap_or_default());
                cut = true;
                break;
            }
            if bytes.len() + chunk.len() > max_bytes {
                return Err(BackendError::malformed(format!(
                    "the answer is larger than {max_bytes} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        // The cut can split the last character. An error with no `error_len`
        // is one that the end of the bytes cut, so only that character goes.
        if cut
            && let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            bytes.truncate(error.valid_up_to());
        }
        let mut body = String::from_utf8_lossy(&bytes).into_owned();
        if cut {
            body.push_str(&format!(
                " [the error body is longer than {MAX_ERROR_BODY_BYTES} bytes, and the rest was left out]"
            ));
        }
        Ok(Answer {
            status,
            headers,
            body,
            anonymous: matches!(self.auth, Auth::Anonymous),
        })
    }
}

/// `url`, parsed, if a request may carry a credential to it
/// ([`may_carry_credential`]).
pub fn endpoint_url(url: &str) -> std::result::Result<Url, String> {
    let parsed = Url::parse(url).map_err(|e| format!("{url} is not a URL: {e}"))?;
    if !may_carry_credential(&parsed) {
        return Err(format!(
            "{url} is not https; a credential must not cross a plaintext connection"
        ));
    }
    Ok(parsed)
}

/// Whether a request may carry a credential to `url`. Plaintext can disclose a
/// credential, so only a loopback host, as a local test server uses, may be
/// `http`. No other scheme may.
pub fn may_carry_credential(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(is_loopback),
        _ => false,
    }
}

/// A host of this machine. A URL writes the IPv6 loopback as `[::1]`.
pub(crate) fn is_loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// One HTTP answer, before its body is read as JSON.
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) headers: HeaderMap,
    pub(crate) body: String,
    pub(crate) anonymous: bool,
}

impl Answer {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// How the request ends: `ok`, or the label of the kind of its status.
    pub(crate) fn outcome(&self) -> &'static str {
        if (200..300).contains(&self.status) {
            "ok"
        } else {
            BackendErrorKind::of_status(self.status).label()
        }
    }

    /// The error of an answer whose status is not 2xx.
    pub(crate) fn error(&self) -> Option<BackendError> {
        (!(200..300).contains(&self.status)).then(|| {
            let error = BackendError::from_status(self.status, &self.body);
            match (self.anonymous, self.status) {
                (true, 401 | 403) => {
                    let code = error.code.clone().unwrap_or_default();
                    error.with_code(format!("{code}; {NO_CREDENTIAL}"))
                }
                _ => error,
            }
        })
    }
}

/// Redirects only within the origin of the first request: a configured header
/// is a credential, and reqwest strips only its own credential headers on a
/// redirect to another host.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let first = attempt.previous().first().map(Url::origin);
        if attempt.previous().len() < 10 && first == Some(attempt.url().origin()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BackendErrorKind;
    use crate::stub::{StubEndpoint, StubResponse};
    use serde_json::json;

    fn client(url: &str) -> Result<RestClient> {
        RestClient::new(url, Auth::Anonymous, Duration::from_secs(5))
    }

    #[test]
    fn a_plaintext_endpoint_is_refused_unless_it_is_loopback() {
        let err = client("http://gateway.example.invalid")
            .err()
            .expect("plaintext is refused");
        assert_eq!(err.kind, BackendErrorKind::Malformed);
        assert!(err.code.as_deref().unwrap().contains("not https"));

        assert!(client("https://gateway.example.invalid").is_ok());
        assert!(
            client("http://127.0.0.1:8080").is_ok(),
            "a local stub needs no certificate"
        );
    }

    #[test]
    fn a_scheme_other_than_https_carries_no_credential_and_http_only_to_the_loopback() {
        for refused in [
            "http://gateway.example.invalid",
            "ftp://localhost",
            "ws://127.0.0.1:8080",
            "file:///tmp/x",
        ] {
            assert!(client(refused).is_err(), "{refused}");
        }
        for allowed in [
            "https://gateway.example.invalid",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(client(allowed).is_ok(), "{allowed}");
        }
    }

    #[test]
    fn a_malformed_endpoint_is_rejected_at_construction() {
        assert!(client("not a url").is_err());
    }

    #[test]
    fn the_signed_host_header_includes_a_non_default_port() {
        // The signed host must match the request's host header.
        assert_eq!(
            client("http://127.0.0.1:8080").unwrap().host,
            "127.0.0.1:8080"
        );
        assert_eq!(
            client("https://gateway.example.invalid").unwrap().host,
            "gateway.example.invalid"
        );
    }

    #[test]
    fn a_path_is_resolved_against_the_endpoints_origin() {
        let base = client("https://gw.example.invalid").unwrap();
        for path in [
            "/target/memories/mem-1/actors",
            "target/memories/mem-1/actors",
        ] {
            assert_eq!(
                base.at(path).as_str(),
                "https://gw.example.invalid/target/memories/mem-1/actors"
            );
        }
    }

    #[test]
    fn an_endpoint_path_stays_a_prefix() {
        let prefixed = client("https://gw.example.invalid/stage/").unwrap();
        assert_eq!(
            prefixed.at("/target/memories/mem-1/actors").as_str(),
            "https://gw.example.invalid/stage/target/memories/mem-1/actors"
        );
    }

    #[test]
    fn a_reserved_character_in_a_path_is_encoded_once() {
        // URL escaping uses one encoding pass. A Gateway that decodes before
        // forwarding may require callers to encode `#` twice as `%2523`.
        let base = client("https://gw.example.invalid").unwrap();
        let url = base.at("/t/memories/m/events/0000#abc");
        assert!(url.as_str().ends_with("/events/0000%23abc"), "{url}");
        assert_eq!(url.fragment(), None, "not split into a fragment");
    }

    #[tokio::test]
    async fn a_post_sends_the_path_and_body_it_was_given() {
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({"ok": true}))]).await;
        let answer = client(stub.base_url())
            .unwrap()
            .post("/stashmem/memories/mem-1/memoryRecords", &json!({"a": 1}))
            .await
            .expect("the stub answers");

        assert_eq!(answer, json!({"ok": true}));
        let request = &stub.requests()[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/stashmem/memories/mem-1/memoryRecords");
        assert_eq!(request.json(), json!({"a": 1}));
        assert_eq!(request.header("content-type"), Some("application/json"));
    }

    #[tokio::test]
    async fn every_call_names_stash_its_version_and_the_os_family() {
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({}))]).await;

        client(stub.base_url()).unwrap().get("/t/x").await.unwrap();

        let expected = format!(
            "stash/{} ({})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS
        );
        assert_eq!(
            stub.requests()[0].header("user-agent"),
            Some(expected.as_str())
        );
    }

    #[tokio::test]
    async fn a_sigv4_call_carries_the_user_agent_and_a_signature() {
        use aws_credential_types::Credentials;
        use aws_credential_types::provider::SharedCredentialsProvider;

        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({}))]).await;
        let signed = RestClient::new(
            stub.base_url(),
            Auth::SigV4 {
                credentials: SharedCredentialsProvider::new(Credentials::for_tests()),
                region: "us-east-1".to_string(),
                service: "bedrock-agentcore".to_string(),
            },
            Duration::from_secs(5),
        )
        .unwrap();

        signed.get("/t/x").await.unwrap();

        let request = &stub.requests()[0];
        assert!(
            request
                .header("user-agent")
                .is_some_and(|agent| agent.starts_with("stash/")),
            "{:?}",
            request.headers
        );
        assert!(
            request
                .header("authorization")
                .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256")),
            "{:?}",
            request.headers
        );
    }

    #[tokio::test]
    async fn a_refusal_of_a_request_with_no_credential_names_auth() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::status(401, "no token"),
            StubResponse::status(403, "denied"),
            StubResponse::status(401, "bad token"),
        ])
        .await;
        let anonymous = client(stub.base_url()).unwrap();
        for _ in 0..2 {
            let error = anonymous.get("/t/x").await.unwrap_err();
            assert!(
                error
                    .code
                    .as_deref()
                    .unwrap_or_default()
                    .contains("add auth = {"),
                "{error}"
            );
        }

        let token = crate::Secret::Env("PATH".to_string().try_into().unwrap());
        let signed =
            RestClient::new(stub.base_url(), Auth::Bearer(token), Duration::from_secs(5)).unwrap();
        let error = signed.get("/t/x").await.unwrap_err();
        assert!(
            !error
                .code
                .as_deref()
                .unwrap_or_default()
                .contains("add auth"),
            "a request with a credential gets no hint: {error}"
        );
    }

    #[tokio::test]
    async fn a_configured_header_is_read_on_every_request_and_sigv4_signs_it() {
        use aws_credential_types::Credentials;
        use aws_credential_types::provider::SharedCredentialsProvider;

        let dir = std::env::temp_dir().join(format!("stash-header-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("id-token");
        std::fs::write(&file, "id-first\n").unwrap();
        let headers: crate::Headers =
            toml::from_str(&format!("X-ID-Token = {{ file = {:?} }}", file.display())).unwrap();
        let stub = StubEndpoint::serving(vec![
            StubResponse::json(json!({})),
            StubResponse::json(json!({})),
        ])
        .await;
        let signed = RestClient::new(
            stub.base_url(),
            Auth::SigV4 {
                credentials: SharedCredentialsProvider::new(Credentials::for_tests()),
                region: "us-east-1".to_string(),
                service: "bedrock-agentcore".to_string(),
            },
            Duration::from_secs(5),
        )
        .unwrap()
        .with_headers(&headers)
        .unwrap();

        signed.get("/t/x").await.unwrap();
        std::fs::write(&file, "id-second").unwrap();
        signed.get("/t/x").await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let requests = stub.requests();
        assert_eq!(requests[0].header("x-id-token"), Some("id-first"));
        assert_eq!(
            requests[1].header("x-id-token"),
            Some("id-second"),
            "a new value in the file needs no restart"
        );
        let authorization = requests[1].header("authorization").unwrap_or_default();
        assert!(
            authorization.contains("x-id-token"),
            "SigV4 signs the header: {authorization}"
        );
    }

    #[tokio::test]
    async fn a_redirect_to_another_origin_is_not_followed_so_no_header_reaches_it() {
        let other = StubEndpoint::serving(vec![StubResponse::json(json!({}))]).await;
        let location = format!("{}/elsewhere", other.base_url());
        let first = StubEndpoint::serving(vec![
            StubResponse::status(307, "").with_header("location", &location),
        ])
        .await;
        let dir = std::env::temp_dir().join(format!("stash-redirect-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("id-token");
        std::fs::write(&file, "secret-id").unwrap();
        let headers: crate::Headers =
            toml::from_str(&format!("X-ID-Token = {{ file = {:?} }}", file.display())).unwrap();
        let client = client(first.base_url())
            .unwrap()
            .with_headers(&headers)
            .unwrap();

        let answer = client.get("/t/x").await;
        let _ = std::fs::remove_dir_all(&dir);

        assert!(answer.is_err(), "the 307 is the answer: {answer:?}");
        assert!(
            other.requests().is_empty(),
            "the ID token went to another origin"
        );
    }

    #[tokio::test]
    async fn a_get_sends_no_body_and_no_content_type() {
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({"ok": true}))]).await;
        client(stub.base_url())
            .unwrap()
            .get("/t/memories/mem-1/memoryRecord/mem-r")
            .await
            .unwrap();

        let request = &stub.requests()[0];
        assert_eq!(request.method, "GET");
        assert_eq!(request.body, "");
        assert_eq!(
            request.header("content-type"),
            None,
            "nothing to describe the type of"
        );
    }

    #[tokio::test]
    async fn no_handshake_precedes_a_rest_call() {
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({}))]).await;
        client(stub.base_url()).unwrap().get("/t/x").await.unwrap();

        assert_eq!(stub.requests().len(), 1);
    }

    #[tokio::test]
    async fn each_request_is_one_span_whose_outcome_follows_the_status() {
        let (spans, _guard) = crate::spans::capture();
        let stub = StubEndpoint::serving(vec![
            StubResponse::json(json!({})),
            StubResponse::status(404, "no"),
            StubResponse::status(429, "slow"),
            StubResponse::status(503, "down"),
        ])
        .await;
        let client = client(stub.base_url()).unwrap();

        for _ in 0..4 {
            let _ = client.get("/t/x").await;
        }

        let outcomes: Vec<_> = spans
            .take_named("request")
            .iter()
            .map(|span| span.field("stash.outcome").unwrap().to_owned())
            .collect();
        assert_eq!(outcomes, ["ok", "not_found", "throttled", "unavailable"]);
    }

    #[tokio::test]
    async fn a_request_that_fails_to_be_signed_never_left_and_makes_no_span() {
        let (spans, _guard) = crate::spans::capture();
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({}))]).await;
        let variable = "STASH_TEST_TOKEN_THAT_IS_NEVER_SET".to_owned();
        let client = RestClient::new(
            stub.base_url(),
            Auth::Bearer(crate::Secret::Env(variable.try_into().unwrap())),
            Duration::from_secs(5),
        )
        .unwrap();

        client.get("/t/x").await.unwrap_err();

        assert!(spans.take_named("request").is_empty());
        assert!(stub.requests().is_empty(), "nothing reached the server");
    }

    #[tokio::test]
    async fn an_error_status_carries_the_services_own_message() {
        let stub = StubEndpoint::serving(vec![StubResponse::status(
            400,
            r#"{"success":false,"error":"No Target found for Target name: memories"}"#,
        )])
        .await;

        let err = client(stub.base_url())
            .unwrap()
            .post("/memories/mem-1/actors", &json!({}))
            .await
            .expect_err("400 is not a result");
        assert_eq!(err.kind, BackendErrorKind::Validation);
        assert!(
            err.code.as_deref().unwrap().contains("No Target found"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_error_body_over_its_bound_is_cut_and_the_error_says_so() {
        let page = format!("<html>{}</html>", "x".repeat(4 * MAX_ERROR_BODY_BYTES));
        let stub = StubEndpoint::serving(vec![StubResponse::status(502, &page)]).await;

        let err = client(stub.base_url())
            .unwrap()
            .get("/t/x")
            .await
            .unwrap_err();

        assert_eq!(
            err.kind,
            BackendErrorKind::Unavailable,
            "the status decides"
        );
        let code = err.code.as_deref().unwrap();
        let kept = format!("HTTP 502: {}", page.get(..MAX_ERROR_BODY_BYTES).unwrap());
        assert!(code.starts_with(&kept), "{} bytes", code.len());
        assert!(
            code.get(kept.len()..)
                .is_some_and(|rest| rest.contains("the rest was left out")),
            "{}",
            code.get(kept.len()..).unwrap_or_default()
        );
        assert!(code.len() < kept.len() + 200, "{} bytes", code.len());
    }

    #[tokio::test]
    async fn an_error_body_is_cut_on_a_character_boundary() {
        // The leading `a` puts each `é` on an odd byte, so the cut by bytes
        // falls inside one.
        let page = format!("a{}", "é".repeat(MAX_ERROR_BODY_BYTES));
        let stub = StubEndpoint::serving(vec![StubResponse::status(502, &page)]).await;

        let err = client(stub.base_url())
            .unwrap()
            .get("/t/x")
            .await
            .unwrap_err();

        let code = err.code.as_deref().unwrap();
        assert!(!code.contains('\u{FFFD}'), "a split character");
        assert!(code.contains("the rest was left out"), "the note");
    }

    #[tokio::test]
    async fn an_empty_body_is_a_success_with_nothing_in_it() {
        let stub = StubEndpoint::serving(vec![StubResponse::status(200, "")]).await;
        let answer = client(stub.base_url()).unwrap().get("/t/x").await.unwrap();
        assert_eq!(answer, Value::Null);
    }

    #[tokio::test]
    async fn a_non_json_body_is_malformed_rather_than_a_string() {
        let stub =
            StubEndpoint::serving(vec![StubResponse::status(200, "<html>oops</html>")]).await;
        let err = client(stub.base_url())
            .unwrap()
            .get("/t/x")
            .await
            .unwrap_err();
        assert_eq!(err.kind, BackendErrorKind::Malformed);
    }

    #[tokio::test]
    async fn a_refused_connection_is_unavailable_and_names_the_url() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}");

        let err = client(&url).unwrap().get("/t").await.unwrap_err();
        assert_eq!(err.kind, BackendErrorKind::Unavailable, "{err}");
        assert!(err.code.as_deref().unwrap().contains(&url), "{err}");
    }

    #[tokio::test]
    async fn a_silent_endpoint_times_out_and_is_retried() {
        // A listener that accepts and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let _held = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await
        });

        let client = RestClient::new(&url, Auth::Anonymous, Duration::from_millis(100)).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), client.get("/t"))
            .await
            .expect("the client's own timeout ends the call")
            .unwrap_err();
        assert_eq!(err.kind, BackendErrorKind::Timeout, "{err}");
        assert!(err.is_transient());
    }

    #[tokio::test]
    async fn a_connect_that_gets_no_answer_ends_at_the_connect_timeout_not_the_request_timeout() {
        // 192.0.2.1 is TEST-NET-1 (RFC 5737), which no network routes, so its
        // connect gets no answer, or an unreachable error at once. Either way
        // the request ends long before its own timeout of 60 s.
        let connect_timeout = Duration::from_millis(500);
        let client = RestClient::with_connect_timeout(
            "https://192.0.2.1",
            Auth::Anonymous,
            Duration::from_secs(60),
            connect_timeout,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(10), client.get("/t"))
            .await
            .expect("the connect timeout ends the call before the request timeout")
            .unwrap_err();
        assert!(started.elapsed() < connect_timeout * 4, "{err}");
        assert!(err.is_transient(), "{err}");
    }

    /// A port on this host that nothing listens on, so a connect to it is
    /// refused at once.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[tokio::test]
    async fn a_request_whose_connect_is_refused_did_not_leave() {
        let client = client(&format!("http://127.0.0.1:{}", closed_port())).unwrap();
        let err = client.get("/t").await.unwrap_err();
        assert!(err.unsent(), "a refused connect sends nothing: {err}");
    }

    #[tokio::test]
    async fn a_request_that_the_server_drops_after_the_connect_may_have_left() {
        // The server takes the connection, reads the request, and closes it
        // with no answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
        });
        let client = client(&format!("http://127.0.0.1:{port}")).unwrap();
        let err = client.get("/t").await.unwrap_err();
        assert!(!err.unsent(), "the request reached the server: {err}");
    }
}
