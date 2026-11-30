//! How a request to an endpoint proves who sends it.

use std::time::SystemTime;

use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};

use crate::config::Secret;
use crate::error::{BackendError, Result};

pub enum Auth {
    /// No credential, for a server that needs none.
    Anonymous,
    /// `Authorization: Bearer <token>`, read for each request. A token in a
    /// file can change while the daemon runs; a variable is fixed when the
    /// daemon starts.
    Bearer(Secret),
    /// AWS SigV4 over the method, the URL, the headers, and the body.
    SigV4 {
        credentials: SharedCredentialsProvider,
        region: String,
        /// The signing name, for example `bedrock-agentcore`.
        service: String,
    },
}

impl Auth {
    /// Adds the credential to `request`. Call it after the last header is set,
    /// because SigV4 signs the headers.
    pub async fn sign(&self, request: &mut reqwest::Request) -> Result<()> {
        let added = match self {
            Auth::Anonymous => Vec::new(),
            Auth::Bearer(token) => {
                vec![(AUTHORIZATION, secret_value(token, "Bearer ", "the token")?)]
            }
            Auth::SigV4 {
                credentials,
                region,
                service,
            } => sigv4(request, credentials, region, service).await?,
        };
        request.headers_mut().extend(added);
        Ok(())
    }
}

/// The header value of `secret` after `prefix`, marked sensitive so that no
/// `Debug` output shows it. `what` names the value in an error. A missing or
/// bad value is transient, because a refresher can write the file, and a
/// restarted daemon can get the variable. It reads `secret` with no cache, so
/// that a request never sends a token that a refresher replaced.
pub(crate) fn secret_value(secret: &Secret, prefix: &str, what: &str) -> Result<HeaderValue> {
    let unavailable = |why: String| BackendError::unavailable().with_code(why);
    let value = secret.read().map_err(unavailable)?;
    let mut value = HeaderValue::from_str(&format!("{prefix}{value}"))
        .map_err(|_| unavailable(format!("{what} is not a valid header value")))?;
    value.set_sensitive(true);
    Ok(value)
}

async fn sigv4(
    request: &reqwest::Request,
    credentials: &SharedCredentialsProvider,
    region: &str,
    service: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let credentials = credentials.provide_credentials().await.map_err(|e| {
        BackendError::unavailable().with_code(format!("no AWS credentials available: {e}"))
    })?;
    let expiry = credentials.expiry();
    let identity = Identity::new(credentials, expiry);
    let params: aws_sigv4::http_request::SigningParams<'_> = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(service)
        .time(SystemTime::now())
        .settings(SigningSettings::default())
        .build()
        .map_err(|e| {
            BackendError::unavailable().with_code(format!("cannot build signing parameters: {e}"))
        })?
        .into();

    let headers = request
        .headers()
        .iter()
        .map(|(name, value)| {
            let value = value.to_str().map_err(|_| {
                BackendError::malformed(format!(
                    "header {name} is not ASCII, so it cannot be signed"
                ))
            })?;
            Ok((name.as_str(), value))
        })
        .collect::<Result<Vec<_>>>()?;
    let body = match request.body() {
        None => &[][..],
        Some(body) => body.as_bytes().ok_or_else(|| {
            BackendError::malformed("a streamed body cannot be signed with SigV4")
        })?,
    };
    let signable = SignableRequest::new(
        request.method().as_str(),
        request.url().as_str(),
        headers.into_iter(),
        SignableBody::Bytes(body),
    )
    .map_err(|e| BackendError::malformed(format!("request is not signable: {e}")))?;

    let (instructions, _signature) = sign(signable, &params)
        .map_err(|e| BackendError::unavailable().with_code(format!("signing failed: {e}")))?
        .into_parts();
    // Query parameters need another signing mode and a changed URL.
    let (headers, params) = instructions.into_parts();
    if !params.is_empty() {
        return Err(BackendError::malformed(
            "SigV4 asked for query-string parameters, which this transport does not apply",
        ));
    }
    headers
        .into_iter()
        .map(|header| {
            let name = HeaderName::from_bytes(header.name().as_bytes());
            let value = HeaderValue::from_str(header.value());
            match (name, value) {
                (Ok(name), Ok(value)) => Ok((name, value)),
                _ => Err(BackendError::malformed(format!(
                    "SigV4 made a header that HTTP cannot carry: {}",
                    header.name()
                ))),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_credential_types::Credentials;

    fn sigv4() -> Auth {
        Auth::SigV4 {
            credentials: SharedCredentialsProvider::new(Credentials::for_tests()),
            region: "us-east-1".to_string(),
            service: "bedrock-agentcore".to_string(),
        }
    }

    fn request(headers: &[(&'static str, &'static str)], body: &'static [u8]) -> reqwest::Request {
        let mut builder = reqwest::Client::new()
            .post("https://gateway.example.invalid/t/memories/mem-1/actors")
            .body(body);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.build().unwrap()
    }

    async fn signed(auth: &Auth, mut request: reqwest::Request) -> reqwest::Request {
        auth.sign(&mut request).await.unwrap();
        request
    }

    fn authorization(request: &reqwest::Request) -> String {
        request.headers()[AUTHORIZATION]
            .to_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn an_anonymous_request_gets_no_headers() {
        let request = signed(&Auth::Anonymous, request(&[], b"{}")).await;
        assert!(request.headers().is_empty());
    }

    #[tokio::test]
    async fn a_signed_request_carries_a_credential_scoped_authorization() {
        let request = signed(&sigv4(), request(&[], b"{}")).await;

        let authorization = authorization(&request);
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 "),
            "{authorization}"
        );
        assert!(
            authorization.contains("us-east-1/bedrock-agentcore/aws4_request"),
            "the credential scope names the region and service: {authorization}"
        );
        assert!(
            request.headers().contains_key("x-amz-date"),
            "signed requests are dated"
        );
    }

    #[tokio::test]
    async fn the_body_is_part_of_the_signature() {
        let one = signed(&sigv4(), request(&[], b"{\"a\":1}")).await;
        let two = signed(&sigv4(), request(&[], b"{\"a\":2}")).await;
        assert_ne!(authorization(&one), authorization(&two));
    }

    #[tokio::test]
    async fn headers_already_on_the_request_are_signed_over() {
        let bare = signed(&sigv4(), request(&[], b"{}")).await;
        let typed = signed(
            &sigv4(),
            request(&[("content-type", "application/json")], b"{}"),
        )
        .await;

        assert!(
            authorization(&typed).contains("content-type"),
            "{}",
            authorization(&typed)
        );
        assert!(!authorization(&bare).contains("content-type"));
    }

    #[tokio::test]
    async fn a_credential_provider_failure_is_transient() {
        use aws_credential_types::provider::{error::CredentialsError, future};

        #[derive(Debug)]
        struct Failing;
        impl ProvideCredentials for Failing {
            fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
            where
                Self: 'a,
            {
                future::ProvideCredentials::ready(Err(CredentialsError::not_loaded("no profile")))
            }
        }

        let auth = Auth::SigV4 {
            credentials: SharedCredentialsProvider::new(Failing),
            region: "us-east-1".to_string(),
            service: "bedrock-agentcore".to_string(),
        };
        let err = auth.sign(&mut request(&[], b"{}")).await.unwrap_err();
        assert!(
            err.is_transient(),
            "the credentials can appear later: {err}"
        );
    }

    fn token_file(text: &str) -> (std::path::PathBuf, Secret) {
        let dir = std::env::temp_dir().join(format!("stash-token-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        std::fs::write(&path, text).unwrap();
        let file = path.to_str().unwrap().to_string().try_into().unwrap();
        (path, Secret::File(file))
    }

    #[tokio::test]
    async fn a_token_file_is_read_on_every_request_so_a_new_token_needs_no_restart() {
        let (path, token) = token_file("ey-first\n");
        let auth = Auth::Bearer(token);

        let first = signed(&auth, request(&[], b"{}")).await;
        assert_eq!(authorization(&first), "Bearer ey-first");
        assert!(first.headers()[AUTHORIZATION].is_sensitive());

        std::fs::write(&path, "ey-second").unwrap();
        let second = signed(&auth, request(&[], b"{}")).await;
        assert_eq!(authorization(&second), "Bearer ey-second");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_missing_or_empty_token_file_is_transient_and_names_its_path() {
        let (path, token) = token_file(" \n");
        let auth = Auth::Bearer(token);
        let shown = path.display().to_string();

        let empty = auth.sign(&mut request(&[], b"{}")).await.unwrap_err();
        assert!(empty.is_transient(), "a refresher can write it: {empty}");
        assert!(empty.code.as_deref().unwrap().contains(&shown), "{empty}");

        std::fs::remove_file(&path).unwrap();
        let missing = auth.sign(&mut request(&[], b"{}")).await.unwrap_err();
        assert!(
            missing.is_transient(),
            "a refresher can write it: {missing}"
        );
        assert!(
            missing.code.as_deref().unwrap().contains(&shown),
            "{missing}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn an_unset_variable_names_itself_in_the_error() {
        let auth = Auth::Bearer(Secret::Env(
            "STASH_TEST_TOKEN_NEVER_SET".to_string().try_into().unwrap(),
        ));
        let err = auth.sign(&mut request(&[], b"{}")).await.unwrap_err();
        assert!(
            err.code
                .as_deref()
                .unwrap()
                .contains("STASH_TEST_TOKEN_NEVER_SET"),
            "{err}"
        );
        assert!(err.is_transient(), "a missing credential may appear");
    }
}
