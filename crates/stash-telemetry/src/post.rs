use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderName, HeaderValue};

/// Where the protobuf of a snapshot goes, and how.
#[derive(Clone)]
pub struct Export {
    /// The base URL of the collector. The request goes to `{endpoint}/v1/metrics`.
    pub endpoint: String,
    /// One header with its whole value, for a credential. It is never printed.
    pub header: Option<(String, Credential)>,
    pub timeout: Duration,
}

/// The value of the credential header, read at each post, so that a value in
/// a file can change while the daemon runs.
#[derive(Clone)]
pub struct Credential(Arc<dyn Fn() -> Result<String, String> + Send + Sync>);

impl Credential {
    pub fn new(read: impl Fn() -> Result<String, String> + Send + Sync + 'static) -> Self {
        Credential(Arc::new(read))
    }

    /// The value now.
    pub fn read(&self) -> Result<String, String> {
        (self.0)()
    }
}

#[cfg(test)]
impl From<&str> for Credential {
    fn from(value: &str) -> Self {
        let value = value.to_owned();
        Credential::new(move || Ok(value.clone()))
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credential")
    }
}

impl std::fmt::Debug for Export {
    /// The credential stays out: only the name of the header shows.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Export")
            .field("endpoint", &self.endpoint)
            .field("header", &self.header.as_ref().map(|(name, _)| name))
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// One POST of an OTLP protobuf message, with one try, no redirect, no proxy,
/// and nothing from the environment. It is not the metrics exporter of
/// `opentelemetry-otlp`, because that exporter needs `reqwest` 0.13, which
/// changes the certificates that each HTTPS source trusts, and it lets
/// `OTEL_EXPORTER_OTLP_HEADERS` replace the configured header.
#[derive(Debug)]
pub(crate) struct Poster {
    url: reqwest::Url,
    host: String,
    header: Option<(HeaderName, Credential)>,
    timeout: Duration,
}

impl Poster {
    pub(crate) fn new(export: &Export) -> Result<Self, String> {
        Poster::to(export, "metrics")
    }

    /// The poster to `{endpoint}/v1/{signal}`. The config crate checks the
    /// endpoint when it reads the config (`check_export_endpoint`), so this
    /// only parses it.
    pub(crate) fn to(export: &Export, signal: &str) -> Result<Self, String> {
        let mut url = reqwest::Url::parse(&export.endpoint)
            .map_err(|error| format!("the endpoint is not a URL: {error}"))?;
        url.path_segments_mut()
            .map_err(|()| "the endpoint cannot hold a path".to_owned())?
            .pop_if_empty()
            .extend(["v1", signal]);
        let header = export
            .header
            .as_ref()
            .map(|(name, value)| {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| format!("{name:?} is not an HTTP header name"))?;
                Ok::<_, String>((name, value.clone()))
            })
            .transpose()?;
        Ok(Poster {
            host: url.host_str().unwrap_or_default().to_owned(),
            url,
            header,
            timeout: export.timeout,
        })
    }

    pub(crate) fn url(&self) -> &reqwest::Url {
        &self.url
    }

    /// The host of the collector, for a log line that must not hold the URL.
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    /// Send `body`. The call blocks the thread that makes it, so it runs on the
    /// reader thread of the SDK, which is not part of an async runtime.
    ///
    /// Each call makes its own small runtime and client, and drops them before
    /// it returns. Nothing outlives the call, so nothing is dropped in an async
    /// context, and nothing depends on the runtime of the daemon.
    pub(crate) fn post(&self, body: Vec<u8>) -> Result<(), String> {
        self.post_encoded(body, None)
    }

    /// [`post`](Self::post) with a `Content-Encoding`.
    pub(crate) fn post_encoded(
        &self,
        body: Vec<u8>,
        encoding: Option<HeaderValue>,
    ) -> Result<(), String> {
        // The reason that a read fails names a variable or a path, and a log
        // must not show where a credential is kept.
        let header = self
            .header
            .as_ref()
            .map(|(name, credential)| {
                let mut value = credential
                    .read()
                    .ok()
                    .and_then(|value| HeaderValue::from_str(&value).ok())
                    .ok_or_else(|| "the credential of the export cannot be read".to_owned())?;
                value.set_sensitive(true);
                Ok::<_, String>((name.clone(), value))
            })
            .transpose()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("the request could not start: {error}"))?;
        // A redirect could send the credential to a host that was never checked.
        // A proxy of the environment would see the post, and the credential in it.
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| "the HTTP client could not be built".to_owned())?;
        let mut request = client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/x-protobuf")
            .body(body);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        if let Some(encoding) = encoding {
            request = request.header(reqwest::header::CONTENT_ENCODING, encoding);
        }
        // The text of a transport error holds the URL, so only its kind goes in
        // the reason.
        // `send` starts the request when it is called, so it runs inside the runtime.
        let response = runtime
            .block_on(async move { request.send().await })
            .map_err(|error| {
                if error.is_timeout() {
                    "the request timed out".to_owned()
                } else if error.is_connect() {
                    "the collector is not reachable".to_owned()
                } else {
                    "the request failed".to_owned()
                }
            })?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!(
                "the collector answered HTTP {}",
                response.status().as_u16()
            ))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
