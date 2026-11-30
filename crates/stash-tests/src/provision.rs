use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_bedrockagentcore::primitives::DateTime;
use aws_sdk_bedrockagentcore::types::{
    MemoryContent, MemoryRecordCreateInput, MemoryRecordSummary, MemoryRecordUpdateInput,
    SearchCriteria,
};
use aws_sdk_bedrockagentcorecontrol::types::{
    AuthorizerConfiguration, AuthorizerType, ConnectorConfiguration, ConnectorSource,
    ConnectorTargetConfiguration, CredentialProviderConfiguration, CredentialProviderType,
    CustomJwtAuthorizerConfiguration, GatewayStatus, HttpConnectorSource,
    HttpConnectorTargetConfiguration, HttpTargetConfiguration, McpTargetConfiguration,
    MemoryStatus, TargetConfiguration, TargetStatus,
};

use aws_smithy_types::Document;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub(crate) const RUNTIME_MEMORY_DESCRIPTION: &str =
    "Disposable Stash Runtime integration test Memory";

/// One connector target that the per-run gateway serves.
pub struct Target {
    /// The target name. The gateway exposes a tool of the target as
    /// `<name>___<tool>`.
    pub name: &'static str,
    /// The connector that the target uses.
    pub connector: &'static str,
    /// The tool to enable on an MCP connector target. The memory target is an
    /// HTTP connector target and has no tool.
    pub tool: Option<&'static str>,
}

impl Target {
    /// The name of the tool as the gateway exposes it, for an MCP target.
    pub fn exposed_tool(&self) -> Option<String> {
        self.tool.map(|tool| format!("{}___{tool}", self.name))
    }
}

/// The memory that the run provisions, reached through the gateway.
pub const MEMORY: Target = Target {
    name: "stashmem",
    connector: "agentcore-memory",
    tool: None,
};

/// The managed web-search connector.
pub const WEB_SEARCH: Target = Target {
    name: "stashweb",
    connector: "web-search",
    tool: Some("WebSearch"),
};

/// The test knowledge base (see [`optional_knowledge_base_id`]).
pub const KNOWLEDGE_BASE: Target = Target {
    name: "stashkb",
    connector: "bedrock-knowledge-bases",
    tool: Some("Retrieve"),
};

/// The test knowledge base. It is a Bedrock managed knowledge base that the
/// `TestKnowledgeBaseStack` test-infra stack keeps in the test account, over
/// the six sections of `docs/design/decisions.md` (one document each) and six
/// AgentCore Memory guide pages. In CI its id comes from the repository
/// secret `CI_TEST_KB_ID`, which holds the stack's `KnowledgeBaseId` output.
/// For `make test-e2e-aws`, it comes from [`crate::infra::ensure`]. Without it,
/// the gateway has no knowledge base target.
pub fn optional_knowledge_base_id() -> Option<String> {
    std::env::var("STASH_TEST_KB_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

/// The AWS Context connector. The context graph is an argument of each
/// `AgenticRetrieve` call, so the target has no parameter (see
/// [`optional_context_graph_id`]).
pub const AWS_CONTEXT: Target = Target {
    name: "stashctx",
    connector: "aws-context",
    tool: Some("AgenticRetrieve"),
};

/// The test context graph. It is an AWS Context context graph in the test
/// account over the Harbor Mutual claims tables in Glue and the claim files in
/// a Bedrock managed knowledge base. In CI its id comes from the repository
/// secret `CI_TEST_CONTEXT_GRAPH_ID`. Without it, the gateway has no
/// aws-context target.
pub fn optional_context_graph_id() -> Option<String> {
    std::env::var("STASH_TEST_CONTEXT_GRAPH_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

pub struct Record {
    pub id: String,
    pub namespaces: Vec<String>,
}

pub struct Gateway {
    pub id: String,
    pub url: String,
}

pub(crate) async fn config() -> aws_config::SdkConfig {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await
}

pub fn memory_id() -> Result<String, Error> {
    optional_memory_id().ok_or_else(|| {
        "STASH_TEST_MEMORY_ID is not set; run `provision` first"
            .to_string()
            .into()
    })
}

pub fn optional_memory_id() -> Option<String> {
    std::env::var("STASH_TEST_MEMORY_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

pub fn optional_gateway_id() -> Option<String> {
    std::env::var("STASH_TEST_GATEWAY_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

fn run() -> String {
    let run = match (
        std::env::var("GITHUB_RUN_ID"),
        std::env::var("GITHUB_RUN_ATTEMPT"),
    ) {
        (Ok(run), Ok(attempt)) => format!("{run}-{attempt}"),
        (Ok(run), Err(_)) => run,
        _ => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after the unix epoch")
            .as_millis()
            .to_string(),
    };
    // Each platform in the CI matrix shares the run id and the attempt, and
    // must still create its own memory and gateway.
    format!("{run}-{}", platform())
}

/// The OS and CPU, for example `linux-x86-64`. A gateway name allows only
/// letters, digits, and `-`, so `x86_64` becomes `x86-64`.
fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH).replace('_', "-")
}

fn name() -> String {
    format!("stash_ci_{}", run().replace('-', "_"))
}

fn runtime_name() -> String {
    format!("stash_ci_runtime_{}", run().replace('-', "_"))
}

fn gateway_name() -> String {
    format!("stash-ci-{}", run())
}

fn gateway_token(what: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after the unix epoch")
        .as_nanos();
    format!("stash-ci-{what}-{nanos}")
}

fn gateway_role_arn() -> Result<String, Error> {
    std::env::var("STASH_TEST_GATEWAY_ROLE_ARN")
        .ok()
        .filter(|arn| !arn.is_empty())
        .ok_or_else(|| {
            "STASH_TEST_GATEWAY_ROLE_ARN is not set; a gateway requires an execution role"
                .to_string()
                .into()
        })
}

pub async fn provision() -> Result<(String, String), Error> {
    provision_named(name(), None).await
}

pub async fn provision_runtime() -> Result<(String, String), Error> {
    provision_named(runtime_name(), Some(RUNTIME_MEMORY_DESCRIPTION)).await
}

async fn provision_named(
    name: String,
    description: Option<&str>,
) -> Result<(String, String), Error> {
    let mut request = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await)
        .create_memory()
        .client_token(&name)
        .name(&name)
        .event_expiry_duration(3);
    if let Some(description) = description {
        request = request.description(description);
    }
    let memory = request
        .send()
        .await?
        .memory
        .ok_or("CreateMemory returned no memory")?;

    Ok((memory.id().to_string(), memory.arn().to_string()))
}

pub async fn await_active(id: &str) -> Result<(), Error> {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);

    for _ in 0..60 {
        let memory = client
            .get_memory()
            .memory_id(id)
            .send()
            .await?
            .memory
            .ok_or("GetMemory returned no memory")?;

        match memory.status() {
            MemoryStatus::Active => return Ok(()),
            MemoryStatus::Failed => {
                let reason = memory.failure_reason().unwrap_or("no reason given");
                return Err(format!("{id} reached FAILED: {reason}").into());
            }
            status => tracing::info!("{}", status.as_str()),
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }

    Err(format!("{id} did not become ACTIVE within 10 minutes").into())
}

pub async fn teardown(id: &str) -> bool {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);
    let mut last = String::new();

    for _ in 0..60 {
        match client.delete_memory().memory_id(id).send().await {
            Ok(_) => return true,
            Err(e) => {
                let e = e.into_service_error();
                if e.is_resource_not_found_exception() {
                    return true;
                }
                last = e.to_string();
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    tracing::warn!("could not delete {id} after 5 minutes: {last}");
    false
}

pub async fn teardown_runtime(id: &str) -> bool {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);
    let mut deletion_requested = false;
    let mut last = String::new();

    for _ in 0..60 {
        if deletion_requested {
            match client.get_memory().memory_id(id).send().await {
                Ok(_) => last = format!("Memory {id} still exists after delete was accepted"),
                Err(error) => {
                    let error = error.into_service_error();
                    if error.is_resource_not_found_exception() {
                        return true;
                    }
                    last = error.to_string();
                }
            }
        } else {
            match client.delete_memory().memory_id(id).send().await {
                Ok(_) => deletion_requested = true,
                Err(error) => {
                    let error = error.into_service_error();
                    if error.is_resource_not_found_exception() {
                        return true;
                    }
                    last = error.to_string();
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    tracing::warn!("could not confirm deletion of {id} after 5 minutes: {last}");
    false
}

/// The MCP version that the end-to-end gateway sources send. The test gateway
/// is created without `supportedVersions`, so it accepts only this version.
pub const GATEWAY_PROTOCOL_VERSION: &str = "2025-03-26";

/// Create the gateway and return its id. The caller records the id before it
/// calls [`add_targets`], so that teardown can find a gateway that setup did
/// not complete.
pub async fn create_gateway() -> Result<String, Error> {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);

    Ok(client
        .create_gateway()
        .client_token(gateway_token("gateway"))
        .name(gateway_name())
        .role_arn(gateway_role_arn()?)
        .authorizer_type(AuthorizerType::AwsIam)
        .send()
        .await?
        .gateway_id)
}

/// The identity provider of the bearer-token tests: the Cognito user pool of
/// the `TestJwtAuthStack` test-infra stack, with its one machine client. In CI
/// each value comes from the repository secret `CI_JWT_<NAME>`, which holds
/// the stack output of the same name. The client secret is not here: only its
/// ARN, which the CI role may read.
pub struct Jwt {
    pub discovery_url: String,
    pub token_endpoint: String,
    pub client_id: String,
    pub scope: String,
    pub client_secret_arn: String,
}

impl Jwt {
    /// The identity provider, when every `STASH_TEST_JWT_*` variable is set.
    pub fn from_env() -> Option<Jwt> {
        let var = |name: &str| {
            std::env::var(format!("STASH_TEST_JWT_{name}"))
                .ok()
                .filter(|value| !value.is_empty())
        };
        Some(Jwt {
            discovery_url: var("DISCOVERY_URL")?,
            token_endpoint: var("TOKEN_ENDPOINT")?,
            client_id: var("CLIENT_ID")?,
            scope: var("SCOPE")?,
            client_secret_arn: var("CLIENT_SECRET_ARN")?,
        })
    }

    /// A new access token of the machine client, by the client-credentials
    /// grant. It is valid for an hour.
    pub async fn token(&self) -> Result<String, Error> {
        let secret = aws_sdk_secretsmanager::Client::new(&config().await)
            .get_secret_value()
            .secret_id(&self.client_secret_arn)
            .send()
            .await?
            .secret_string
            .ok_or("the client secret has no string")?;
        let secret: serde_json::Value = serde_json::from_str(&secret)?;
        let client_secret = secret["clientSecret"]
            .as_str()
            .ok_or("the client secret has no clientSecret")?;

        let response = reqwest::Client::new()
            .post(&self.token_endpoint)
            .basic_auth(&self.client_id, Some(client_secret))
            .form(&[
                ("grant_type", "client_credentials"),
                ("scope", self.scope.as_str()),
            ])
            .send()
            .await?;
        // The body of a refusal names only the error, never the secret.
        let status = response.status();
        let body: serde_json::Value = serde_json::from_slice(&response.bytes().await?)?;
        body["access_token"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                format!("the token endpoint refused the client ({status}): {body}").into()
            })
    }
}

pub fn optional_jwt_gateway_id() -> Option<String> {
    std::env::var("STASH_TEST_JWT_GATEWAY_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

/// Create the gateway of the bearer-token tests and return its id: a gateway
/// whose `CUSTOM_JWT` authorizer accepts the access tokens of `jwt`'s one
/// client. Like [`create_gateway`], the caller records the id before it calls
/// [`add_web_search`].
pub async fn create_jwt_gateway(jwt: &Jwt) -> Result<String, Error> {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);

    Ok(client
        .create_gateway()
        .client_token(gateway_token("jwt-gateway"))
        .name(format!("stash-ci-jwt-{}", run()))
        .role_arn(gateway_role_arn()?)
        .authorizer_type(AuthorizerType::CustomJwt)
        .authorizer_configuration(AuthorizerConfiguration::CustomJwtAuthorizer(
            CustomJwtAuthorizerConfiguration::builder()
                .discovery_url(&jwt.discovery_url)
                .allowed_clients(&jwt.client_id)
                .build()?,
        ))
        .send()
        .await?
        .gateway_id)
}

/// Put only the web-search target behind gateway `id`, and return the gateway.
/// If this fails, the gateway is deleted.
pub async fn add_web_search(id: &str) -> Result<Gateway, Error> {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);

    let added = async {
        let url = await_gateway_ready(&client, id).await?;
        add_connector_target(&client, id, &WEB_SEARCH, HashMap::new()).await?;
        Ok::<_, Error>(url)
    }
    .await;
    match added {
        Ok(url) => Ok(Gateway {
            id: id.to_string(),
            url,
        }),
        Err(e) => {
            if !teardown_gateway(id).await {
                tracing::warn!("gateway {id} is not deleted; teardown-jwt-gateway must delete it");
            }
            Err(e)
        }
    }
}

/// Put the test connector targets behind gateway `id`, and return the gateway
/// URL: one for the memory `memory_id`, one for web search, one for the
/// knowledge base `knowledge_base_id` when it is set, and one for AWS Context
/// when `context_graph_id` is set. If this fails, the gateway is deleted.
pub async fn add_targets(
    id: &str,
    memory_id: &str,
    knowledge_base_id: Option<&str>,
    context_graph_id: Option<&str>,
) -> Result<Gateway, Error> {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);

    match with_target(&client, id, memory_id, knowledge_base_id, context_graph_id).await {
        Ok(url) => Ok(Gateway {
            id: id.to_string(),
            url,
        }),
        Err(e) => {
            if !teardown_gateway(id).await {
                tracing::warn!("gateway {id} is not deleted; teardown-gateway must delete it");
            }
            Err(e)
        }
    }
}

async fn with_target(
    client: &aws_sdk_bedrockagentcorecontrol::Client,
    id: &str,
    memory_id: &str,
    knowledge_base_id: Option<&str>,
    context_graph_id: Option<&str>,
) -> Result<String, Error> {
    let url = await_gateway_ready(client, id).await?;

    let target = client
        .create_gateway_target()
        .client_token(gateway_token(MEMORY.name))
        .gateway_identifier(id)
        .name(MEMORY.name)
        .target_configuration(TargetConfiguration::Http(
            HttpTargetConfiguration::Connector(
                HttpConnectorTargetConfiguration::builder()
                    .source(
                        HttpConnectorSource::builder()
                            .connector_id(MEMORY.connector)
                            .build()?,
                    )
                    .parameters("memoryId", memory_id)
                    .build(),
            ),
        ))
        .credential_provider_configurations(
            CredentialProviderConfiguration::builder()
                .credential_provider_type(CredentialProviderType::CallerIamCredentials)
                .build()?,
        )
        .send()
        .await?
        .target_id;

    await_target_ready(client, id, &target).await?;

    // The web-search connector calls the web as the gateway's execution role, so
    // that role, not the caller, needs `bedrock-agentcore:InvokeWebSearch`.
    add_connector_target(client, id, &WEB_SEARCH, HashMap::new()).await?;

    if let Some(knowledge_base_id) = knowledge_base_id {
        // Like web search, the knowledge base connector calls the backend as the
        // gateway's execution role: it checks the knowledge base at create time,
        // and retrieves from it.
        let parameters = HashMap::from([(
            "knowledgeBaseId".to_string(),
            Document::String(knowledge_base_id.to_string()),
        )]);
        add_connector_target(client, id, &KNOWLEDGE_BASE, parameters).await?;
    }

    if context_graph_id.is_some() {
        // The connector calls AgenticRetrieve as the gateway's execution role.
        add_connector_target(client, id, &AWS_CONTEXT, HashMap::new()).await?;
    }

    Ok(url)
}

/// Create the MCP connector target `target` behind gateway `id`, with
/// `parameters` as the values of its tool, and wait until it is READY. The
/// target calls its backend as the gateway's execution role.
async fn add_connector_target(
    client: &aws_sdk_bedrockagentcorecontrol::Client,
    id: &str,
    target: &Target,
    parameters: HashMap<String, Document>,
) -> Result<(), Error> {
    let tool = target
        .tool
        .ok_or_else(|| format!("target {} has no tool to enable", target.name))?;
    let created = client
        .create_gateway_target()
        .client_token(gateway_token(target.name))
        .gateway_identifier(id)
        .name(target.name)
        .target_configuration(TargetConfiguration::Mcp(McpTargetConfiguration::Connector(
            ConnectorTargetConfiguration::builder()
                .source(
                    ConnectorSource::builder()
                        .connector_id(target.connector)
                        .build()?,
                )
                // The connector rejects a configuration without parameter
                // values, so a tool with none gets an empty object.
                .configurations(
                    ConnectorConfiguration::builder()
                        .name(tool)
                        .parameter_values(Document::Object(parameters))
                        .build()?,
                )
                .build(),
        )))
        .credential_provider_configurations(
            CredentialProviderConfiguration::builder()
                .credential_provider_type(CredentialProviderType::GatewayIamRole)
                .build()?,
        )
        .send()
        .await?
        .target_id;
    await_target_ready(client, id, &created).await
}

fn reasons(reasons: Option<Vec<String>>) -> String {
    reasons.unwrap_or_default().join("; ")
}

/// How often a wait for a resource to be ready checks it. A gateway takes
/// some 10 s, and a target or a seeded record a second or two, so a check every
/// 5 s spent most of each wait asleep.
const READY_POLL: Duration = Duration::from_secs(1);

/// The checks of [`READY_POLL`] in five minutes, the most that a wait lasts.
const READY_POLLS: u32 = 300;

async fn await_gateway_ready(
    client: &aws_sdk_bedrockagentcorecontrol::Client,
    id: &str,
) -> Result<String, Error> {
    for _ in 0..READY_POLLS {
        let gateway = client.get_gateway().gateway_identifier(id).send().await?;

        match &gateway.status {
            GatewayStatus::Ready => {
                return gateway
                    .gateway_url
                    .ok_or_else(|| format!("gateway {id} is READY with no url").into());
            }
            GatewayStatus::Failed | GatewayStatus::UpdateUnsuccessful | GatewayStatus::Deleting => {
                return Err(format!(
                    "gateway {id} reached {}: {}",
                    gateway.status.as_str(),
                    reasons(gateway.status_reasons)
                )
                .into());
            }
            status => tracing::info!("{}", status.as_str()),
        }
        tokio::time::sleep(READY_POLL).await;
    }

    Err(format!("gateway {id} did not become READY within 5 minutes").into())
}

async fn await_target_ready(
    client: &aws_sdk_bedrockagentcorecontrol::Client,
    id: &str,
    target: &str,
) -> Result<(), Error> {
    for _ in 0..READY_POLLS {
        let got = client
            .get_gateway_target()
            .gateway_identifier(id)
            .target_id(target)
            .send()
            .await?;

        match &got.status {
            TargetStatus::Ready => return Ok(()),
            // A target that waits for authorization does not continue in CI,
            // because no operator is present to give it.
            TargetStatus::Failed
            | TargetStatus::UpdateUnsuccessful
            | TargetStatus::SynchronizeUnsuccessful
            | TargetStatus::Deleting
            | TargetStatus::CreatePendingAuth
            | TargetStatus::UpdatePendingAuth
            | TargetStatus::SynchronizePendingAuth => {
                return Err(format!(
                    "target {target} reached {}: {}",
                    got.status.as_str(),
                    reasons(got.status_reasons)
                )
                .into());
            }
            status => tracing::info!("{}", status.as_str()),
        }
        tokio::time::sleep(READY_POLL).await;
    }

    Err(format!("target {target} did not become READY within 5 minutes").into())
}

pub async fn teardown_gateway(id: &str) -> bool {
    let client = aws_sdk_bedrockagentcorecontrol::Client::new(&config().await);

    if let Err(e) = delete_targets(&client, id).await {
        tracing::warn!("could not delete the targets of {id}: {e}");
    }

    let mut last = String::new();
    for _ in 0..60 {
        match client.delete_gateway().gateway_identifier(id).send().await {
            Ok(_) => return true,
            Err(e) => {
                let e = e.into_service_error();
                if e.is_resource_not_found_exception() {
                    return true;
                }
                last = e.to_string();
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    tracing::warn!("could not delete gateway {id} after 5 minutes: {last}");
    false
}

async fn delete_targets(
    client: &aws_sdk_bedrockagentcorecontrol::Client,
    id: &str,
) -> Result<(), Error> {
    let listed = client
        .list_gateway_targets()
        .gateway_identifier(id)
        .send()
        .await?;

    for target in listed.items() {
        client
            .delete_gateway_target()
            .gateway_identifier(id)
            .target_id(target.target_id())
            .send()
            .await?;
    }
    Ok(())
}

/// Write one record into `namespace` of memory `id`, after the mount of a test
/// is warm. The token carries a marker of this run, because the service refuses
/// a token it has seen with other parameters, and a second run against the same
/// memory sends another timestamp.
pub async fn seed_one(id: &str, namespace: &str, text: &str) -> Result<(), Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    let now = SystemTime::now();
    let token = format!("one-{}", crate::marker());
    let response = client
        .batch_create_memory_records()
        .memory_id(id)
        .client_token(token.clone())
        .records(
            MemoryRecordCreateInput::builder()
                .request_identifier(token.clone())
                .namespaces(namespace)
                .content(MemoryContent::Text(text.to_string()))
                .timestamp(DateTime::from(now))
                .build()?,
        )
        .send()
        .await?;

    let failed = response.failed_records();
    if failed.is_empty() {
        return Ok(());
    }
    Err(format!("{namespace}: the write failed: {failed:?}").into())
}

/// Wait until a search of memory `id` finds `text` in `namespace`. A record is
/// not searchable the moment it is written, and this asks the backend directly,
/// so the wait leaves no file in the mount of a test.
pub async fn await_searchable(id: &str, namespace: &str, text: &str) -> Result<(), Error> {
    const LIMIT: Duration = Duration::from_secs(180);
    const STEP: Duration = Duration::from_secs(5);
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    let deadline = SystemTime::now() + LIMIT;
    let mut last = String::from("no answer yet");
    while SystemTime::now() < deadline {
        match client
            .retrieve_memory_records()
            .memory_id(id)
            .namespace(namespace)
            .search_criteria(
                SearchCriteria::builder()
                    .search_query(text.to_string())
                    .top_k(10)
                    .build()?,
            )
            .send()
            .await
        {
            Ok(answer) => {
                let found = answer.memory_record_summaries().iter().any(|record| {
                    matches!(record.content(), Some(MemoryContent::Text(found)) if found == text)
                });
                if found {
                    return Ok(());
                }
                last = format!(
                    "{} record(s), none of them this one",
                    answer.memory_record_summaries().len()
                );
            }
            Err(error) => last = error.to_string(),
        }
        tokio::time::sleep(STEP).await;
    }
    Err(format!("{namespace}: not searchable within {LIMIT:?}: {last}").into())
}

pub async fn seed(id: &str) -> Result<usize, Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    let now = DateTime::from(SystemTime::now());
    let mut request = client
        .batch_create_memory_records()
        .memory_id(id)
        .client_token(format!("seed-{id}"));

    for (i, (namespace, text)) in crate::fixture::RECORDS.iter().enumerate() {
        request = request.records(
            MemoryRecordCreateInput::builder()
                .request_identifier(format!("r{i}"))
                .namespaces(*namespace)
                .content(MemoryContent::Text(text.to_string()))
                .timestamp(now)
                .build()?,
        );
    }

    let response = request.send().await?;

    let failed = response.failed_records();
    if !failed.is_empty() {
        return Err(format!("{} record(s) failed to seed: {failed:?}", failed.len()).into());
    }

    let written = response.successful_records().len();
    await_listable(&client, id, "/", written).await?;
    Ok(written)
}

/// The records in `namespace` of the memory `id`, once at least `expected`
/// of them list.
pub async fn await_records_in(
    id: &str,
    namespace: &str,
    expected: usize,
) -> Result<Vec<MemoryRecordSummary>, Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    await_listable(&client, id, namespace, expected).await
}

async fn await_listable(
    client: &aws_sdk_bedrockagentcore::Client,
    id: &str,
    namespace: &str,
    expected: usize,
) -> Result<Vec<MemoryRecordSummary>, Error> {
    for _ in 0..READY_POLLS {
        let listed = client
            .list_memory_records()
            .memory_id(id)
            .namespace_path(namespace)
            .max_results(100)
            .send()
            .await?
            .memory_record_summaries;

        if listed.len() >= expected {
            return Ok(listed);
        }
        tokio::time::sleep(READY_POLL).await;
    }

    Err(format!("only some of {expected} record(s) became listable within 5 minutes").into())
}

pub async fn delete_record(memory_id: &str, record_id: &str) -> Result<(), Error> {
    aws_sdk_bedrockagentcore::Client::new(&config().await)
        .delete_memory_record()
        .memory_id(memory_id)
        .memory_record_id(record_id)
        .send()
        .await?;
    Ok(())
}

fn text_of(content: Option<&MemoryContent>) -> Result<String, Error> {
    match content {
        Some(MemoryContent::Text(text)) => Ok(text.clone()),
        other => Err(format!("expected text content, got {other:?}").into()),
    }
}

pub async fn record_in(memory_id: &str, namespace: &str) -> Result<Record, Error> {
    let listed = aws_sdk_bedrockagentcore::Client::new(&config().await)
        .list_memory_records()
        .memory_id(memory_id)
        .namespace_path(namespace)
        .max_results(100)
        .send()
        .await?;

    let record = listed
        .memory_record_summaries
        .into_iter()
        .next()
        .ok_or_else(|| format!("no record in {namespace}; re-run `make test-setup-seed`"))?;

    Ok(Record {
        id: record.memory_record_id().to_string(),
        namespaces: record.namespaces().to_vec(),
    })
}

pub async fn mutate_and_await(memory_id: &str, record: &Record, text: &str) -> Result<(), Error> {
    let client = aws_sdk_bedrockagentcore::Client::new(&config().await);
    let mut update = MemoryRecordUpdateInput::builder()
        .memory_record_id(&record.id)
        .timestamp(DateTime::from(SystemTime::now()))
        .content(MemoryContent::Text(text.to_string()));
    for namespace in &record.namespaces {
        update = update.namespaces(namespace);
    }

    let failed = client
        .batch_update_memory_records()
        .memory_id(memory_id)
        .records(update.build()?)
        .send()
        .await?
        .failed_records;
    if !failed.is_empty() {
        return Err(format!("could not update {}: {failed:?}", record.id).into());
    }

    for _ in 0..30 {
        let got = client
            .get_memory_record()
            .memory_id(memory_id)
            .memory_record_id(&record.id)
            .send()
            .await?;
        let current = got
            .memory_record()
            .ok_or_else(|| format!("GetMemoryRecord returned no record for {}", record.id))?;
        if text_of(current.content())? == text {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    Err(format!("GetMemoryRecord never reported the update to {}", record.id).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_resource_names_fit_both_services_and_name_the_platform() {
        // A CI run id has 11 digits today. A memory name is at most 48
        // characters of letters, digits, and `_`, starting with a letter. A
        // gateway name allows letters, digits, and `-`.
        // SAFETY: no other test in this crate reads these variables.
        unsafe {
            std::env::set_var("GITHUB_RUN_ID", "98765432109");
            std::env::set_var("GITHUB_RUN_ATTEMPT", "12");
        }
        let (memory, runtime_memory, gateway) = (name(), runtime_name(), gateway_name());
        assert!(runtime_memory.starts_with("stash_ci_runtime_"));
        assert!(memory.ends_with(&platform().replace('-', "_")), "{memory}");
        assert!(
            runtime_memory.ends_with(&platform().replace('-', "_")),
            "{runtime_memory}"
        );
        assert!(gateway.ends_with(&platform()), "{gateway}");
        assert!(
            memory.len() <= 48,
            "{memory} is {} characters",
            memory.len()
        );
        assert!(
            runtime_memory.len() <= 48,
            "{runtime_memory} is {} characters",
            runtime_memory.len()
        );
        assert!(
            memory
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "{memory}"
        );
        assert!(
            runtime_memory
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "{runtime_memory}"
        );
        assert!(
            gateway
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "{gateway}"
        );
    }
}
