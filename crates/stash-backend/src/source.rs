use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::auth::Auth;
use crate::aws::AwsConnection;
use crate::capability::CapabilitySet;
use crate::config::{AwsCredentials, Endpoint, EndpointAuth, EnvValue};
use crate::error::{BackendError, Result};
use crate::hydration::HydrationPlan;
use crate::mcp::McpClient;
use crate::rest::RestClient;
use crate::stdio;

/// The service name that SigV4 signs each request for: AgentCore, which runs the
/// Gateway and other MCP servers.
const GATEWAY_SERVICE: &str = "bedrock-agentcore";

/// The limit on each call to an endpoint.
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(30);

/// One kind of store while a mount runs, usually a client and its config. It
/// returns records of any [`FileProjection`] type; `Mounted` renders each with
/// the templates of its type, and retries. [`CAPABILITIES`](Self::CAPABILITIES)
/// names the capability traits that the kind implements.
///
/// [`FileProjection`]: crate::FileProjection
pub trait Source: Sized + Send + Sync + 'static {
    /// The kind's part of the config of one source: its table in the config
    /// file, less the keys that every source has. Its schema gives the loader's
    /// key check, the questions of the TUI, and the docs.
    type Config: DeserializeOwned
        + Serialize
        + JsonSchema
        + Clone
        + PartialEq
        + fmt::Debug
        + Send
        + Sync
        + 'static;

    const CAPABILITIES: CapabilitySet<Self>;

    /// The checks between the keys of a config, which no one key's type can
    /// make. The loader runs them after it reads the table.
    fn validate_config(_config: &Self::Config) -> std::result::Result<(), String> {
        Ok(())
    }

    /// Builds the runtime from its config. A kind that must know what the store
    /// has before it serves, such as the tools of an MCP server, calls it here.
    fn init(
        config: Self::Config,
        clients: &SharedClients,
    ) -> impl Future<Output = Result<Self>> + Send;

    /// What the running source knows about itself, for its `_sources` file.
    fn source_description(&self) -> Option<String> {
        None
    }

    /// What the server of the source says about how to use it, in its own
    /// words. An agent that reaches the server without Stash gets this text,
    /// so the `stash mcp` server gives it also.
    fn instructions(&self) -> Option<String> {
        None
    }

    /// What to load when the mount starts.
    fn hydration_plan(&self) -> HydrationPlan {
        HydrationPlan::default()
    }

    /// Stops the local process of the source, and waits for it to end. A
    /// kind with no local process has nothing to stop.
    fn stop(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// The clients that the sources of one mount share. Sources with the same
/// credentials, or the same endpoint, get one client.
#[derive(Default)]
pub struct SharedClients {
    aws: Shared<AwsCredentials, AwsConnection>,
    rest: Shared<Endpoint, RestClient>,
    /// Keyed also by the protocol version that the client sends.
    mcp: Shared<(Endpoint, Option<String>), McpClient>,
}

type Shared<K, C> = Mutex<HashMap<K, Arc<C>>>;

impl SharedClients {
    pub fn aws(&self, credentials: &AwsCredentials) -> Arc<AwsConnection> {
        let mut aws = lock(&self.aws);
        let connection = aws.entry(credentials.clone()).or_insert_with(|| {
            let profile = credentials.profile.as_deref().map(str::to_string);
            Arc::new(AwsConnection::new(profile))
        });
        Arc::clone(connection)
    }

    /// A REST client for `endpoint`, as for an HTTP connector target.
    pub async fn rest(&self, endpoint: &Endpoint) -> Result<Arc<RestClient>> {
        let shared = lock(&self.rest).get(endpoint).cloned();
        if let Some(client) = shared {
            return Ok(client);
        }
        let auth = self.auth(endpoint).await?;
        let client = Arc::new(
            RestClient::new(endpoint.url(), auth, ENDPOINT_TIMEOUT)?
                .with_headers(endpoint.headers())?,
        );
        let mut rest = lock(&self.rest);
        Ok(Arc::clone(rest.entry(endpoint.clone()).or_insert(client)))
    }

    /// An MCP client for `endpoint`. `protocol_version` overrides the client's
    /// default, so it is part of what two sources must share.
    pub async fn mcp(
        &self,
        endpoint: &Endpoint,
        protocol_version: Option<&str>,
    ) -> Result<Arc<McpClient>> {
        let key = (endpoint.clone(), protocol_version.map(str::to_string));
        let shared = lock(&self.mcp).get(&key).cloned();
        if let Some(client) = shared {
            return Ok(client);
        }
        let mut client = McpClient::http(self.rest(endpoint).await?);
        if let Some(version) = protocol_version {
            client = client.with_protocol_version(version);
        }
        let mut mcp = lock(&self.mcp);
        Ok(Arc::clone(mcp.entry(key).or_insert(Arc::new(client))))
    }

    /// An MCP client for a local server that runs as `program` with `args`
    /// and `env`. It is never shared: each source runs its own process, which
    /// stops when the source's mount stops.
    pub fn mcp_stdio(
        &self,
        program: &str,
        args: &[String],
        env: &BTreeMap<String, EnvValue>,
        protocol_version: Option<&str>,
    ) -> Arc<McpClient> {
        let start = stdio::start(program, program, args, env);
        let mut client = McpClient::stdio(start, ENDPOINT_TIMEOUT);
        if let Some(version) = protocol_version {
            client = client.with_protocol_version(version);
        }
        Arc::new(client)
    }

    async fn auth(&self, endpoint: &Endpoint) -> Result<Auth> {
        match endpoint.auth() {
            EndpointAuth::SigV4(credentials) => {
                let region = endpoint.region().ok_or_else(|| {
                    BackendError::validation().with_code(format!(
                        "endpoint {:?} uses SigV4, but names no region",
                        endpoint.url()
                    ))
                })?;
                let sdk = self.aws(credentials).sdk_config(region).await;
                let credentials = sdk.credentials_provider().ok_or_else(|| {
                    BackendError::access_denied().with_code(format!(
                        "endpoint {:?} uses SigV4, but the AWS credential chain resolved nothing",
                        endpoint.url()
                    ))
                })?;
                Ok(Auth::SigV4 {
                    credentials,
                    region: region.to_string(),
                    service: GATEWAY_SERVICE.to_string(),
                })
            }
            EndpointAuth::Bearer(token) => Ok(Auth::Bearer(token.clone())),
            EndpointAuth::Anonymous {} => Ok(Auth::Anonymous),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NonBlank, Secret};

    fn endpoint(url: &str, variable: &str) -> Endpoint {
        let auth = EndpointAuth::Bearer(Secret::Env(
            NonBlank::try_from(variable.to_string()).unwrap(),
        ));
        Endpoint::new(url, Some("us-east-1"), auth).unwrap()
    }

    #[tokio::test]
    async fn sources_with_one_endpoint_share_one_client_and_another_endpoint_gets_its_own() {
        let clients = SharedClients::default();
        let one = endpoint("https://one.example.invalid/mcp", "TOKEN");

        let first = clients.rest(&one).await.unwrap();
        assert!(Arc::ptr_eq(&first, &clients.rest(&one).await.unwrap()));
        let other_auth = endpoint("https://one.example.invalid/mcp", "OTHER");
        assert!(!Arc::ptr_eq(
            &first,
            &clients.rest(&other_auth).await.unwrap()
        ));

        let mcp = clients.mcp(&one, None).await.unwrap();
        assert!(Arc::ptr_eq(&mcp, &clients.mcp(&one, None).await.unwrap()));
        assert!(!Arc::ptr_eq(
            &mcp,
            &clients.mcp(&one, Some("2025-03-26")).await.unwrap()
        ));
    }

    #[test]
    fn sources_with_one_profile_share_one_aws_connection() {
        let clients = SharedClients::default();
        let team = AwsCredentials {
            profile: Some(NonBlank::try_from("team".to_string()).unwrap()),
        };
        assert!(Arc::ptr_eq(&clients.aws(&team), &clients.aws(&team)));
        assert!(!Arc::ptr_eq(
            &clients.aws(&team),
            &clients.aws(&AwsCredentials::default())
        ));
    }
}
