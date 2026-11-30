use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_bedrockagentcore::primitives::Blob;
use aws_sdk_bedrockagentcorecontrol::types::{
    AgentRuntimeArtifact, AgentRuntimeEndpointStatus, AgentRuntimeStatus, ContainerConfiguration,
    FilesystemConfiguration, NetworkConfiguration, NetworkMode, ProtocolConfiguration,
    RequestHeaderConfiguration, S3FilesAccessPointConfiguration, ServerProtocol, VpcConfig,
};
use serde::Deserialize;

use crate::provision::{Error, RUNTIME_MEMORY_DESCRIPTION};

pub const DEFAULT_CONFIG_PARAMETER: &str = "/stash/test-infra/runtime/us-west-2/config";
pub const CONFIG_PARAMETER_ENV: &str = "STASH_TEST_RUNTIME_CONFIG_PARAMETER";
pub const EXPECTED_ACCOUNT_ENV: &str = "STASH_TEST_RUNTIME_ACCOUNT_ID";
pub const IMAGE_ENV: &str = "STASH_TEST_RUNTIME_IMAGE_URI";
pub const GATEWAY_TOKEN_ENV: &str = "STASH_TEST_RUNTIME_GATEWAY_TOKEN";
pub const GATEWAY_URL_ENV: &str = "STASH_TEST_RUNTIME_JWT_GATEWAY_URL";
pub const GATEWAY_TARGET_ENV: &str = "STASH_TEST_RUNTIME_JWT_GATEWAY_TARGET";
pub const RESOURCE_DIR_ENV: &str = "STASH_TEST_RUNTIME_RESOURCE_DIR";
const STORAGE_PREFIX: &str = "/mnt/stash";
const PLATFORM_VERSION: &str = "V2";
const RUNTIME_NAME_PREFIX: &str = "stash_rt_";
const RUNTIME_SESSION_PREFIX: &str = "stash-runtime-e2e-";
const MEMORY_NAME_PREFIX: &str = "stash_ci_runtime_";
const RUNTIME_DESCRIPTION: &str = "Disposable Stash Runtime integration test";
const ENDPOINT_DESCRIPTION: &str = "Disposable Stash Runtime integration test endpoint";
const RUNTIME_READY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const ENDPOINT_READY_TIMEOUT: Duration = Duration::from_secs(12 * 60);
const RESOURCE_DELETE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const RUNTIME_POLL_INTERVAL: Duration = Duration::from_secs(10);
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(60);
const REQUEST_HEADER_NAME: &str = "X-Amzn-Bedrock-AgentCore-Runtime-Custom-x-stash-runtime-test";
const GATEWAY_TOKEN_HEADER_NAME: &str =
    "X-Amzn-Bedrock-AgentCore-Runtime-Custom-x-stash-runtime-gateway-token";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Foundation {
    pub base_role_arn: String,
    pub s3_fs_fuse_role_arn: String,
    pub s3_files_read_write_role_arn: String,
    pub s3_files_read_only_role_arn: String,
    pub s3_bucket: String,
    pub s3_files_access_point_arn: String,
    pub subnet_ids: Vec<String>,
    pub runtime_security_group_ids: Vec<String>,
    pub ecr_repository_uri: String,
}

impl Foundation {
    pub fn parse(value: &str) -> Result<Self, Error> {
        Self::parse_from(DEFAULT_CONFIG_PARAMETER, value)
    }

    fn parse_from(source: &str, value: &str) -> Result<Self, Error> {
        let foundation: Self = serde_json::from_str(value)
            .map_err(|error| format!("{source} is not valid Runtime test JSON: {error}"))?;
        foundation.validate(source)?;
        Ok(foundation)
    }

    pub async fn load(sdk: &aws_config::SdkConfig) -> Result<Self, Error> {
        let parameter = config_parameter();
        let response = aws_sdk_ssm::Client::new(sdk)
            .get_parameter()
            .name(&parameter)
            .send()
            .await?;
        let value = response
            .parameter()
            .and_then(|parameter| parameter.value())
            .ok_or_else(|| format!("{parameter} has no value"))?;
        Self::parse_from(&parameter, value)
    }

    pub fn execution_role(&self, scenario: Scenario) -> &str {
        match scenario {
            Scenario::MissingStoragePrefix => &self.base_role_arn,
            Scenario::S3FsFuse => &self.s3_fs_fuse_role_arn,
            Scenario::S3FilesReadWrite => &self.s3_files_read_write_role_arn,
            Scenario::S3FilesReadOnly => &self.s3_files_read_only_role_arn,
        }
    }

    pub async fn require_expected_environment(
        &self,
        sdk: &aws_config::SdkConfig,
    ) -> Result<(), Error> {
        let expected = required_env(EXPECTED_ACCOUNT_ENV)?;
        let region = sdk
            .region()
            .ok_or("the AWS SDK configuration has no region")?
            .as_ref();
        let actual = aws_sdk_sts::Client::new(sdk)
            .get_caller_identity()
            .send()
            .await?
            .account()
            .ok_or("STS GetCallerIdentity returned no account")?
            .to_string();
        if actual != expected {
            return Err(format!(
                "refusing Runtime test mutation: STS account is {actual}, expected {expected}"
            )
            .into());
        }
        for (name, arn) in [
            ("baseRoleArn", self.base_role_arn.as_str()),
            ("s3FsFuseRoleArn", self.s3_fs_fuse_role_arn.as_str()),
            (
                "s3FilesReadWriteRoleArn",
                self.s3_files_read_write_role_arn.as_str(),
            ),
            (
                "s3FilesReadOnlyRoleArn",
                self.s3_files_read_only_role_arn.as_str(),
            ),
            (
                "s3FilesAccessPointArn",
                self.s3_files_access_point_arn.as_str(),
            ),
        ] {
            require_arn_account(name, arn, &expected)?;
        }
        for (name, arn) in [
            ("baseRoleArn", self.base_role_arn.as_str()),
            ("s3FsFuseRoleArn", self.s3_fs_fuse_role_arn.as_str()),
            (
                "s3FilesReadWriteRoleArn",
                self.s3_files_read_write_role_arn.as_str(),
            ),
            (
                "s3FilesReadOnlyRoleArn",
                self.s3_files_read_only_role_arn.as_str(),
            ),
        ] {
            require_arn(name, arn, "iam", "", "role/")?;
        }
        require_s3_files_access_point_arn(
            "s3FilesAccessPointArn",
            &self.s3_files_access_point_arn,
            region,
        )?;
        let expected_repository_prefix = format!("{expected}.dkr.ecr.{region}.amazonaws.com/");
        if !self
            .ecr_repository_uri
            .starts_with(&expected_repository_prefix)
        {
            return Err(format!(
                "{} field ecrRepositoryUri is outside expected account/region {expected}/{region}",
                config_parameter()
            )
            .into());
        }
        Ok(())
    }

    pub async fn cleanup_stale_resources(
        &self,
        sdk: &aws_config::SdkConfig,
        minimum_age: Duration,
    ) -> Result<(), Error> {
        self.require_expected_environment(sdk).await?;
        let cutoff = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .saturating_sub(minimum_age.as_secs()) as i64;
        let client = aws_sdk_bedrockagentcorecontrol::Client::new(sdk);
        let mut cleanup_failed = false;

        let mut next_token = None;
        loop {
            let page = client
                .list_agent_runtimes()
                .set_next_token(next_token)
                .send()
                .await?;
            for runtime in page.agent_runtimes() {
                if runtime
                    .agent_runtime_name()
                    .starts_with(RUNTIME_NAME_PREFIX)
                    && runtime.description() == RUNTIME_DESCRIPTION
                    && runtime.last_updated_at().secs() < cutoff
                {
                    tracing::info!(
                        "deleting stale Runtime {} ({})",
                        runtime.agent_runtime_name(),
                        runtime.agent_runtime_id()
                    );
                    if let Err(error) =
                        delete_runtime_resources(&client, runtime.agent_runtime_id()).await
                    {
                        cleanup_failed = true;
                        tracing::warn!(
                            "could not delete stale Runtime {}: {error}",
                            runtime.agent_runtime_id()
                        );
                    }
                }
            }
            next_token = page.next_token().map(ToOwned::to_owned);
            if next_token.is_none() {
                break;
            }
        }

        let mut next_token = None;
        loop {
            let page = client
                .list_memories()
                .set_next_token(next_token)
                .send()
                .await?;
            for summary in page.memories() {
                if summary.created_at().secs() >= cutoff {
                    continue;
                }
                let Some(id) = summary.id() else {
                    continue;
                };
                let memory = match client.get_memory().memory_id(id).send().await {
                    Ok(output) => output.memory,
                    Err(error) => {
                        cleanup_failed = true;
                        tracing::warn!("could not inspect stale Memory candidate {id}: {error}");
                        continue;
                    }
                };
                if memory.as_ref().is_some_and(|memory| {
                    is_runtime_test_memory(memory.name(), memory.description())
                }) {
                    tracing::info!("deleting stale Memory {id}");
                    if let Err(error) = client.delete_memory().memory_id(id).send().await {
                        cleanup_failed = true;
                        tracing::warn!("could not delete stale Memory {id}: {error}");
                    }
                }
            }
            next_token = page.next_token().map(ToOwned::to_owned);
            if next_token.is_none() {
                break;
            }
        }
        if cleanup_failed {
            return Err("one or more stale Runtime test resources could not be cleaned up".into());
        }
        Ok(())
    }

    pub async fn cleanup_s3fs_session(
        &self,
        sdk: &aws_config::SdkConfig,
        session_id: &str,
    ) -> Result<(), Error> {
        if !session_id.starts_with(RUNTIME_SESSION_PREFIX) {
            return Err(format!(
                "refusing S3 cleanup for session {session_id:?}: expected prefix {RUNTIME_SESSION_PREFIX:?}"
            )
            .into());
        }
        self.require_expected_environment(sdk).await?;
        let client = aws_sdk_s3::Client::new(sdk);
        let expected = required_env(EXPECTED_ACCOUNT_ENV)?;
        let prefix = format!("sessions/{session_id}/");
        let mut key_marker = None;
        let mut version_marker = None;
        loop {
            let page = client
                .list_object_versions()
                .bucket(&self.s3_bucket)
                .expected_bucket_owner(&expected)
                .prefix(&prefix)
                .set_key_marker(key_marker)
                .set_version_id_marker(version_marker)
                .send()
                .await?;
            let mut objects = Vec::new();
            for (key, version) in page
                .versions()
                .iter()
                .filter_map(|object| object.key().zip(object.version_id()))
                .chain(
                    page.delete_markers()
                        .iter()
                        .filter_map(|object| object.key().zip(object.version_id())),
                )
            {
                objects.push(
                    aws_sdk_s3::types::ObjectIdentifier::builder()
                        .key(key)
                        .version_id(version)
                        .build()?,
                );
            }
            if !objects.is_empty() {
                let deleted = client
                    .delete_objects()
                    .bucket(&self.s3_bucket)
                    .expected_bucket_owner(&expected)
                    .delete(
                        aws_sdk_s3::types::Delete::builder()
                            .set_objects(Some(objects))
                            .quiet(true)
                            .build()?,
                    )
                    .send()
                    .await?;
                require_complete_s3_delete(deleted.errors().len(), &prefix)?;
            }
            key_marker = page.next_key_marker().map(ToOwned::to_owned);
            version_marker = page.next_version_id_marker().map(ToOwned::to_owned);
            if key_marker.is_none() {
                break;
            }
        }
        Ok(())
    }

    fn validate(&self, source: &str) -> Result<(), Error> {
        for (name, value) in [
            ("baseRoleArn", self.base_role_arn.as_str()),
            ("s3FsFuseRoleArn", self.s3_fs_fuse_role_arn.as_str()),
            (
                "s3FilesReadWriteRoleArn",
                self.s3_files_read_write_role_arn.as_str(),
            ),
            (
                "s3FilesReadOnlyRoleArn",
                self.s3_files_read_only_role_arn.as_str(),
            ),
            ("s3Bucket", self.s3_bucket.as_str()),
            (
                "s3FilesAccessPointArn",
                self.s3_files_access_point_arn.as_str(),
            ),
            ("ecrRepositoryUri", self.ecr_repository_uri.as_str()),
        ] {
            require_value(source, name, value)?;
        }
        require_values(source, "subnetIds", &self.subnet_ids)?;
        require_values(
            source,
            "runtimeSecurityGroupIds",
            &self.runtime_security_group_ids,
        )?;
        require_identifiers(source, "subnetIds", &self.subnet_ids, "subnet-")?;
        require_identifiers(
            source,
            "runtimeSecurityGroupIds",
            &self.runtime_security_group_ids,
            "sg-",
        )?;
        if self.s3_bucket.contains('/') || self.s3_bucket.len() < 3 || self.s3_bucket.len() > 63 {
            return Err(format!("{source} field s3Bucket is not a valid S3 bucket name").into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scenario {
    S3FilesReadWrite,
    S3FsFuse,
    MissingStoragePrefix,
    S3FilesReadOnly,
}

impl Scenario {
    fn storage_prefix(self) -> Option<&'static str> {
        match self {
            Self::MissingStoragePrefix => None,
            Self::S3FsFuse | Self::S3FilesReadWrite | Self::S3FilesReadOnly => Some(STORAGE_PREFIX),
        }
    }

    fn filesystem(self, foundation: &Foundation) -> Result<Option<FilesystemConfiguration>, Error> {
        match self {
            Self::S3FilesReadWrite | Self::S3FilesReadOnly => {
                Ok(Some(FilesystemConfiguration::S3FilesAccessPoint(
                    S3FilesAccessPointConfiguration::builder()
                        .access_point_arn(&foundation.s3_files_access_point_arn)
                        .mount_path(STORAGE_PREFIX)
                        .build()?,
                )))
            }
            Self::MissingStoragePrefix | Self::S3FsFuse => Ok(None),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Exercise {
    pub session_id: String,
    pub durable_marker_before: bool,
    pub local_marker_before: bool,
    pub storage_mount: Option<CommandResult>,
    pub create: CommandResult,
    pub bind: CommandResult,
    pub bind_again: CommandResult,
    pub status: CommandResult,
    pub search: CommandResult,
    pub ingest: Option<CommandResult>,
    pub files: Vec<String>,
    #[serde(default)]
    pub commands: BTreeMap<String, CommandResult>,
    #[serde(default)]
    pub facts: BTreeMap<String, bool>,
    #[serde(default)]
    pub file_sets: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct CommandResult {
    pub code: i32,
    pub output: String,
}

pub struct DisposableRuntime {
    id: String,
    arn: String,
    endpoint_name: String,
    control: aws_sdk_bedrockagentcorecontrol::Client,
    data: aws_sdk_bedrockagentcore::Client,
    invocation_headers: Option<InvocationHeaders>,
    cleanup_marker: Option<PathBuf>,
}

#[derive(Clone)]
struct InvocationHeaders {
    forwarded_value: String,
    gateway_token: String,
}

impl DisposableRuntime {
    pub async fn create(
        sdk: &aws_config::SdkConfig,
        foundation: &Foundation,
        scenario: Scenario,
        memory_arn: &str,
    ) -> Result<Self, Error> {
        foundation.require_expected_environment(sdk).await?;
        require_arn_account(
            "STASH_TEST_MEMORY_ARN",
            memory_arn,
            &required_env(EXPECTED_ACCOUNT_ENV)?,
        )?;
        let image = required_env(IMAGE_ENV)?;
        if !image.starts_with(&format!("{}:", foundation.ecr_repository_uri)) {
            return Err(format!(
                "{IMAGE_ENV} must be a tagged image in {}",
                foundation.ecr_repository_uri
            )
            .into());
        }

        let vpc = VpcConfig::builder()
            .set_subnets(Some(foundation.subnet_ids.clone()))
            .set_security_groups(Some(foundation.runtime_security_group_ids.clone()))
            .build()?;
        let network = NetworkConfiguration::builder()
            .network_mode(NetworkMode::Vpc)
            .network_mode_config(vpc)
            .build()?;
        let artifact = AgentRuntimeArtifact::ContainerConfiguration(
            ContainerConfiguration::builder()
                .container_uri(image)
                .build()?,
        );
        let protocol = ProtocolConfiguration::builder()
            .server_protocol(ServerProtocol::Http)
            .build()?;
        let token = unique_token("stash-runtime");
        let name = unique("stash_rt");
        let control = aws_sdk_bedrockagentcorecontrol::Client::new(sdk);
        let invocation_headers = if scenario == Scenario::S3FilesReadWrite {
            Some(InvocationHeaders {
                forwarded_value: unique("stash-runtime-header"),
                gateway_token: required_env(GATEWAY_TOKEN_ENV)?,
            })
        } else {
            None
        };
        let mut request = control
            .create_agent_runtime()
            .agent_runtime_name(name)
            .agent_runtime_artifact(artifact)
            .role_arn(foundation.execution_role(scenario))
            .network_configuration(network)
            .protocol_configuration(protocol)
            .client_token(token)
            .description(RUNTIME_DESCRIPTION)
            .platform_version(PLATFORM_VERSION)
            .environment_variables("STASH_TEST_MEMORY_ARN", memory_arn)
            .environment_variables("RUST_LOG", "info")
            .environment_variables("DO_NOT_TRACK", "1");
        if invocation_headers.is_some() {
            request = request
                .environment_variables("STASH_TEST_RUNTIME_AUTH_PROBES", "1")
                .environment_variables("STASH_TEST_JWT_GATEWAY_URL", required_env(GATEWAY_URL_ENV)?)
                .environment_variables(
                    "STASH_TEST_JWT_GATEWAY_TARGET",
                    required_env(GATEWAY_TARGET_ENV)?,
                )
                .request_header_configuration(RequestHeaderConfiguration::RequestHeaderAllowlist(
                    vec![
                        REQUEST_HEADER_NAME.to_string(),
                        GATEWAY_TOKEN_HEADER_NAME.to_string(),
                    ],
                ));
        }
        if let Some(storage_prefix) = scenario.storage_prefix() {
            request = request.environment_variables("STASH_STORAGE_PREFIX", storage_prefix);
        }
        if scenario == Scenario::S3FsFuse {
            request =
                request.environment_variables("STASH_TEST_S3FS_BUCKET", &foundation.s3_bucket);
        }
        if let Some(filesystem) = scenario.filesystem(foundation)? {
            request = request.filesystem_configurations(filesystem);
        }
        tracing::info!("provisioning {scenario:?} Runtime");
        let created = request.send().await?;
        let version = created.agent_runtime_version().to_string();
        let endpoint_name = unique("stash_ep");
        tracing::info!(
            "created Runtime {} version {} ({})",
            created.agent_runtime_id(),
            version,
            created.agent_runtime_arn()
        );
        let mut runtime = Self {
            id: created.agent_runtime_id().to_string(),
            arn: created.agent_runtime_arn().to_string(),
            endpoint_name,
            control,
            data: aws_sdk_bedrockagentcore::Client::new(sdk),
            invocation_headers,
            cleanup_marker: None,
        };
        runtime.cleanup_marker = match register_runtime(&runtime.id) {
            Ok(marker) => marker,
            Err(error) => {
                return match runtime.delete_runtime().await {
                    Ok(()) => Err(error),
                    Err(cleanup_error) => Err(format!(
                        "{error}; deleting the unregistered disposable Runtime also failed: \
                         {cleanup_error}"
                    )
                    .into()),
                };
            }
        };
        if let Err(error) = runtime.await_runtime_ready().await {
            return match runtime.delete().await {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(format!(
                    "{error}; deleting the failed disposable Runtime also failed: {cleanup_error}"
                )
                .into()),
            };
        }
        if let Err(error) = runtime.create_endpoint(&version).await {
            return match runtime.delete().await {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(format!(
                    "{error}; deleting the disposable Runtime after endpoint creation failed: \
                     {cleanup_error}"
                )
                .into()),
            };
        }
        if let Err(error) = runtime.await_endpoint_ready().await {
            return match runtime.delete().await {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(format!(
                    "{error}; deleting the failed disposable Runtime endpoint also failed: \
                     {cleanup_error}"
                )
                .into()),
            };
        }
        Ok(runtime)
    }

    pub async fn invoke(
        &self,
        scenario: &str,
        session_id: &str,
        payload: serde_json::Value,
    ) -> Result<Exercise, Error> {
        let payload = Blob::new(serde_json::to_vec(&payload)?);
        let started = tokio::time::Instant::now();
        let invocation = async {
            let request = self
                .data
                .invoke_agent_runtime()
                .agent_runtime_arn(&self.arn)
                .runtime_session_id(session_id)
                .qualifier(&self.endpoint_name)
                .payload(payload);
            let output = match self.invocation_headers.clone() {
                Some(headers) => {
                    request
                        .customize()
                        .mutate_request(move |request| {
                            request
                                .headers_mut()
                                .insert(REQUEST_HEADER_NAME, headers.forwarded_value.clone());
                            request
                                .headers_mut()
                                .insert(GATEWAY_TOKEN_HEADER_NAME, headers.gateway_token.clone());
                        })
                        .send()
                        .await?
                }
                None => request.send().await?,
            };
            if output.status_code().is_some_and(|status| status >= 400) {
                return Err(format!(
                    "InvokeAgentRuntime returned HTTP status {:?}",
                    output.status_code()
                )
                .into());
            }
            let bytes = output.response.collect().await?.into_bytes();
            serde_json::from_slice(&bytes)
                .map_err(|error| format!("Runtime response is not Exercise JSON: {error}").into())
        };
        tokio::pin!(invocation);
        let mut progress = tokio::time::interval(PROGRESS_LOG_INTERVAL);
        progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        progress.tick().await;
        tracing::info!(
            "invoking Runtime {} session {session_id}: {scenario}",
            self.id
        );
        loop {
            tokio::select! {
                result = &mut invocation => {
                    tracing::info!(
                        "Runtime {} session {session_id} responded after {}s: {scenario}",
                        self.id,
                        started.elapsed().as_secs()
                    );
                    return result;
                }
                _ = progress.tick() => tracing::info!(
                    "Runtime {} session {session_id} is still running after {}s: {scenario}",
                    self.id,
                    started.elapsed().as_secs()
                ),
            }
        }
    }

    pub async fn stop_session(&self, session_id: &str) -> Result<(), Error> {
        tracing::info!("stopping Runtime {} session {session_id}", self.id);
        self.data
            .stop_runtime_session()
            .agent_runtime_arn(&self.arn)
            .runtime_session_id(session_id)
            .qualifier(&self.endpoint_name)
            .send()
            .await?;
        tracing::info!("accepted stop for Runtime {} session {session_id}", self.id);
        Ok(())
    }

    pub async fn delete(self) -> Result<(), Error> {
        delete_runtime_resources(&self.control, &self.id).await?;
        if let Some(marker) = self.cleanup_marker {
            fs::remove_file(&marker)
                .map_err(|error| format!("could not remove {}: {error}", marker.display()))?;
        }
        Ok(())
    }

    async fn create_endpoint(&self, version: &str) -> Result<(), Error> {
        self.control
            .create_agent_runtime_endpoint()
            .agent_runtime_id(&self.id)
            .name(&self.endpoint_name)
            .agent_runtime_version(version)
            .client_token(unique_token("stash-endpoint"))
            .description(ENDPOINT_DESCRIPTION)
            .send()
            .await?;
        tracing::info!(
            "created Runtime endpoint {} for {}",
            self.endpoint_name,
            self.id
        );
        Ok(())
    }

    async fn await_runtime_ready(&self) -> Result<(), Error> {
        let started = tokio::time::Instant::now();
        let deadline = started + RUNTIME_READY_TIMEOUT;
        let mut next_progress = started;
        loop {
            let runtime = self
                .control
                .get_agent_runtime()
                .agent_runtime_id(&self.id)
                .send()
                .await?;
            match runtime.status() {
                AgentRuntimeStatus::Ready => {
                    if runtime.platform_version() != Some(PLATFORM_VERSION) {
                        return Err(format!(
                            "Runtime {} is ready on platform {:?}, expected {PLATFORM_VERSION}",
                            self.id,
                            runtime.platform_version()
                        )
                        .into());
                    }
                    tracing::info!(
                        "Runtime {} reached READY after {}s",
                        self.id,
                        started.elapsed().as_secs()
                    );
                    return Ok(());
                }
                AgentRuntimeStatus::CreateFailed => {
                    return Err(format!(
                        "Runtime {} failed creation: {}",
                        self.id,
                        runtime.failure_reason().unwrap_or("no reason returned")
                    )
                    .into());
                }
                status if tokio::time::Instant::now() >= deadline => {
                    return Err(format!(
                        "Runtime {} stayed {} for {:?}",
                        self.id,
                        status.as_str(),
                        RUNTIME_READY_TIMEOUT
                    )
                    .into());
                }
                status => {
                    let now = tokio::time::Instant::now();
                    if now >= next_progress {
                        tracing::info!(
                            "waiting for Runtime {}: state {}, elapsed {}s",
                            self.id,
                            status.as_str(),
                            started.elapsed().as_secs()
                        );
                        next_progress = now + PROGRESS_LOG_INTERVAL;
                    }
                    tokio::time::sleep(RUNTIME_POLL_INTERVAL).await;
                }
            }
        }
    }

    async fn await_endpoint_ready(&self) -> Result<(), Error> {
        let started = tokio::time::Instant::now();
        let deadline = started + ENDPOINT_READY_TIMEOUT;
        let mut next_progress = started;
        loop {
            let endpoint = self
                .control
                .get_agent_runtime_endpoint()
                .agent_runtime_id(&self.id)
                .endpoint_name(&self.endpoint_name)
                .send()
                .await?;
            match endpoint.status() {
                AgentRuntimeEndpointStatus::Ready => {
                    tracing::info!(
                        "Runtime endpoint {} reached READY after {}s",
                        self.endpoint_name,
                        started.elapsed().as_secs()
                    );
                    return Ok(());
                }
                AgentRuntimeEndpointStatus::CreateFailed => {
                    return Err(format!(
                        "Runtime endpoint {} failed creation: {}",
                        self.endpoint_name,
                        endpoint.failure_reason().unwrap_or("no reason returned")
                    )
                    .into());
                }
                status if tokio::time::Instant::now() >= deadline => {
                    return Err(format!(
                        "Runtime endpoint {} stayed {} for {:?}",
                        self.endpoint_name,
                        status.as_str(),
                        ENDPOINT_READY_TIMEOUT
                    )
                    .into());
                }
                status => {
                    let now = tokio::time::Instant::now();
                    if now >= next_progress {
                        tracing::info!(
                            "waiting for Runtime endpoint {}: state {}, elapsed {}s",
                            self.endpoint_name,
                            status.as_str(),
                            started.elapsed().as_secs()
                        );
                        next_progress = now + PROGRESS_LOG_INTERVAL;
                    }
                    tokio::time::sleep(RUNTIME_POLL_INTERVAL).await;
                }
            }
        }
    }

    async fn delete_runtime(&self) -> Result<(), Error> {
        self.control
            .delete_agent_runtime()
            .agent_runtime_id(&self.id)
            .send()
            .await?;
        Ok(())
    }
}

pub fn required_env(name: &str) -> Result<String, Error> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{name} is required").into())
}

pub async fn cleanup_stale_resources(minimum_age: Duration) -> Result<(), Error> {
    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let foundation = Foundation::load(&sdk).await?;
    foundation.cleanup_stale_resources(&sdk, minimum_age).await
}

pub async fn cleanup_recorded_resources() -> Result<(), Error> {
    let Some(directory) = std::env::var_os(RESOURCE_DIR_ENV).map(PathBuf::from) else {
        tracing::info!("no Runtime cleanup directory is configured");
        return Ok(());
    };
    if !directory.exists() {
        return Ok(());
    }
    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await;
    let foundation = Foundation::load(&sdk).await?;
    foundation.require_expected_environment(&sdk).await?;
    let control = aws_sdk_bedrockagentcorecontrol::Client::new(&sdk);
    let mut cleanup_failed = false;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let runtime_id = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("{} contains a non-UTF-8 entry", directory.display()))?;
        if !runtime_id.starts_with(RUNTIME_NAME_PREFIX) {
            return Err(format!(
                "{} contains unexpected Runtime marker {runtime_id:?}",
                directory.display()
            )
            .into());
        }
        match delete_runtime_resources(&control, &runtime_id).await {
            Ok(()) => {
                fs::remove_file(entry.path())?;
            }
            Err(error) => {
                cleanup_failed = true;
                tracing::warn!("could not delete recorded Runtime {runtime_id}: {error}");
            }
        }
    }
    if cleanup_failed {
        return Err("could not delete every recorded disposable Runtime".into());
    }
    Ok(())
}

fn config_parameter() -> String {
    std::env::var(CONFIG_PARAMETER_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CONFIG_PARAMETER.to_string())
}

fn register_runtime(runtime_id: &str) -> Result<Option<PathBuf>, Error> {
    let Some(directory) = std::env::var_os(RESOURCE_DIR_ENV).map(PathBuf::from) else {
        return Ok(None);
    };
    fs::create_dir_all(&directory)?;
    let marker = directory.join(runtime_id);
    fs::write(&marker, [])?;
    Ok(Some(marker))
}

fn require_arn_account(name: &str, arn: &str, expected: &str) -> Result<(), Error> {
    let account = arn
        .split(':')
        .nth(4)
        .ok_or_else(|| format!("{name} is not an ARN"))?;
    if account != expected {
        return Err(format!("{name} belongs to account {account}, expected {expected}").into());
    }
    Ok(())
}

fn require_arn(
    name: &str,
    arn: &str,
    service: &str,
    region: &str,
    resource_prefix: &str,
) -> Result<(), Error> {
    let fields = arn.split(':').collect::<Vec<_>>();
    if fields.len() < 6
        || fields[0] != "arn"
        || fields[2] != service
        || fields[3] != region
        || !fields[5].starts_with(resource_prefix)
    {
        return Err(format!(
            "{name} must be an {service} ARN in region {region:?} with resource prefix {resource_prefix}"
        )
        .into());
    }
    Ok(())
}

fn require_s3_files_access_point_arn(name: &str, arn: &str, region: &str) -> Result<(), Error> {
    require_arn(name, arn, "s3files", region, "file-system/")?;
    let resource = arn
        .splitn(6, ':')
        .nth(5)
        .ok_or_else(|| format!("{name} is not an ARN"))?;
    let fields = resource.split('/').collect::<Vec<_>>();
    if fields.len() != 4
        || fields[0] != "file-system"
        || !fields[1].starts_with("fs-")
        || fields[1].len() == 3
        || fields[2] != "access-point"
        || !fields[3].starts_with("fsap-")
        || fields[3].len() == 5
    {
        return Err(format!(
            "{name} must identify an S3 Files access point as file-system/fs-.../access-point/fsap-..."
        )
        .into());
    }
    Ok(())
}

fn unique(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after the Unix epoch")
        .as_nanos();
    format!("{prefix}_{}_{}", std::process::id(), nanos)
}

fn unique_token(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after the Unix epoch")
        .as_nanos();
    format!("{prefix}-{}-{nanos}", std::process::id())
}

fn require_value(source: &str, name: &str, value: &str) -> Result<(), Error> {
    if value.trim().is_empty() {
        return Err(format!("{source} field {name} must not be empty").into());
    }
    Ok(())
}

fn require_values(source: &str, name: &str, values: &[String]) -> Result<(), Error> {
    if values.is_empty() {
        return Err(format!("{source} field {name} must not be empty").into());
    }
    for value in values {
        require_value(source, name, value)?;
    }
    Ok(())
}

fn is_runtime_test_memory(name: &str, description: Option<&str>) -> bool {
    name.starts_with(MEMORY_NAME_PREFIX) && description == Some(RUNTIME_MEMORY_DESCRIPTION)
}

fn require_complete_s3_delete(error_count: usize, prefix: &str) -> Result<(), Error> {
    if error_count != 0 {
        return Err(format!(
            "S3 reported {error_count} per-object deletion error(s) for Runtime test prefix {prefix:?}"
        )
        .into());
    }
    Ok(())
}

fn require_identifiers(
    source: &str,
    name: &str,
    values: &[String],
    prefix: &str,
) -> Result<(), Error> {
    if let Some(value) = values.iter().find(|value| !value.starts_with(prefix)) {
        return Err(format!("{source} field {name} contains invalid identifier {value:?}").into());
    }
    Ok(())
}

async fn delete_runtime_resources(
    control: &aws_sdk_bedrockagentcorecontrol::Client,
    runtime_id: &str,
) -> Result<(), Error> {
    tracing::info!("deleting disposable Runtime {runtime_id}");
    let mut next_token = None;
    loop {
        let page = control
            .list_agent_runtime_endpoints()
            .agent_runtime_id(runtime_id)
            .set_next_token(next_token)
            .send()
            .await?;
        for endpoint in page.runtime_endpoints() {
            if endpoint.name() == "DEFAULT" {
                continue;
            }
            tracing::info!(
                "requesting deletion of Runtime endpoint {} for {runtime_id}",
                endpoint.name()
            );
            control
                .delete_agent_runtime_endpoint()
                .agent_runtime_id(runtime_id)
                .endpoint_name(endpoint.name())
                .client_token(unique_token("stash-delete-endpoint"))
                .send()
                .await?;
        }
        next_token = page.next_token().map(ToOwned::to_owned);
        if next_token.is_none() {
            break;
        }
    }

    let endpoint_delete_started = tokio::time::Instant::now();
    let deadline = endpoint_delete_started + RESOURCE_DELETE_TIMEOUT;
    let mut next_progress = endpoint_delete_started;
    loop {
        let endpoints = control
            .list_agent_runtime_endpoints()
            .agent_runtime_id(runtime_id)
            .send()
            .await?;
        if endpoints
            .runtime_endpoints()
            .iter()
            .all(|endpoint| endpoint.name() == "DEFAULT")
        {
            tracing::info!(
                "Runtime {runtime_id} endpoints deleted after {}s",
                endpoint_delete_started.elapsed().as_secs()
            );
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "Runtime {runtime_id} endpoints were not deleted within {RESOURCE_DELETE_TIMEOUT:?}"
            )
            .into());
        }
        let now = tokio::time::Instant::now();
        if now >= next_progress {
            tracing::info!(
                "waiting for Runtime {runtime_id} endpoints to delete: elapsed {}s",
                endpoint_delete_started.elapsed().as_secs()
            );
            next_progress = now + PROGRESS_LOG_INTERVAL;
        }
        tokio::time::sleep(RUNTIME_POLL_INTERVAL).await;
    }

    tracing::info!("requesting deletion of Runtime {runtime_id}");
    control
        .delete_agent_runtime()
        .agent_runtime_id(runtime_id)
        .send()
        .await?;

    let runtime_delete_started = tokio::time::Instant::now();
    let deadline = runtime_delete_started + RESOURCE_DELETE_TIMEOUT;
    let mut next_progress = runtime_delete_started;
    loop {
        match control
            .get_agent_runtime()
            .agent_runtime_id(runtime_id)
            .send()
            .await
        {
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_resource_not_found_exception()) =>
            {
                tracing::info!(
                    "Runtime {runtime_id} deleted after {}s",
                    runtime_delete_started.elapsed().as_secs()
                );
                return Ok(());
            }
            Err(error) => return Err(error.into()),
            Ok(_) if tokio::time::Instant::now() >= deadline => {
                return Err(format!(
                    "Runtime {runtime_id} was not deleted within {RESOURCE_DELETE_TIMEOUT:?}"
                )
                .into());
            }
            Ok(_) => {
                let now = tokio::time::Instant::now();
                if now >= next_progress {
                    tracing::info!(
                        "waiting for Runtime {runtime_id} to delete: elapsed {}s",
                        runtime_delete_started.elapsed().as_secs()
                    );
                    next_progress = now + PROGRESS_LOG_INTERVAL;
                }
                tokio::time::sleep(RUNTIME_POLL_INTERVAL).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_CONFIG_PARAMETER, Foundation, Scenario, is_runtime_test_memory,
        require_complete_s3_delete, require_s3_files_access_point_arn, unique_token,
    };
    use crate::provision::RUNTIME_MEMORY_DESCRIPTION;

    const CONFIG: &str = r#"{
        "baseRoleArn": "arn:aws:iam::123456789012:role/base",
        "s3FsFuseRoleArn": "arn:aws:iam::123456789012:role/s3fs",
        "s3FilesReadWriteRoleArn": "arn:aws:iam::123456789012:role/rw",
        "s3FilesReadOnlyRoleArn": "arn:aws:iam::123456789012:role/ro",
        "s3Bucket": "stash-runtime-tests",
        "s3FilesAccessPointArn": "arn:aws:s3files:us-east-1:123456789012:file-system/fs-test/access-point/fsap-test",
        "subnetIds": ["subnet-a", "subnet-b"],
        "runtimeSecurityGroupIds": ["sg-runtime"],
        "ecrRepositoryUri": "123456789012.dkr.ecr.us-east-1.amazonaws.com/stash-runtime-tests"
    }"#;

    #[test]
    fn the_runtime_image_config_matches_the_current_stash_schema() {
        let rendered = include_str!("../runtime/stash.toml")
            .replace(
                "__MEMORY_ARN__",
                "arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/test-abcdefghij",
            )
            .replace("__JWT_GATEWAY_URL__", "https://gateway.example.com/mcp")
            .replace("__JWT_GATEWAY_TARGET__", "runtime-web-search");

        stash_config::read_document(&rendered)
            .expect("the Runtime image must ship a config accepted by this Stash build");
    }

    #[test]
    fn foundation_maps_each_storage_scenario_to_its_execution_role() {
        let foundation = Foundation::parse(CONFIG).expect("valid foundation");

        assert_eq!(
            foundation.execution_role(Scenario::S3FilesReadWrite),
            "arn:aws:iam::123456789012:role/rw"
        );
        assert_eq!(
            foundation.execution_role(Scenario::S3FsFuse),
            "arn:aws:iam::123456789012:role/s3fs"
        );
        assert_eq!(
            foundation.execution_role(Scenario::MissingStoragePrefix),
            "arn:aws:iam::123456789012:role/base"
        );
        assert_eq!(
            foundation.execution_role(Scenario::S3FilesReadOnly),
            "arn:aws:iam::123456789012:role/ro"
        );
    }

    #[test]
    fn only_the_missing_prefix_scenario_omits_the_runtime_storage_prefix() {
        assert_eq!(Scenario::MissingStoragePrefix.storage_prefix(), None);
        assert_eq!(
            Scenario::S3FilesReadWrite.storage_prefix(),
            Some("/mnt/stash")
        );
        assert_eq!(
            Scenario::S3FilesReadOnly.storage_prefix(),
            Some("/mnt/stash")
        );
        assert_eq!(Scenario::S3FsFuse.storage_prefix(), Some("/mnt/stash"));
    }

    #[test]
    fn foundation_rejects_a_missing_contract_field() {
        let value = CONFIG.replace(
            r#",
        "ecrRepositoryUri": "123456789012.dkr.ecr.us-east-1.amazonaws.com/stash-runtime-tests""#,
            "",
        );

        let error = Foundation::parse(&value)
            .expect_err("a missing ECR repository must fail")
            .to_string();

        assert!(error.contains(DEFAULT_CONFIG_PARAMETER), "{error}");
        assert!(error.contains("ecrRepositoryUri"), "{error}");
    }

    #[test]
    fn foundation_rejects_an_empty_network_list() {
        let value = CONFIG.replace(
            r#""runtimeSecurityGroupIds": ["sg-runtime"]"#,
            r#""runtimeSecurityGroupIds": []"#,
        );

        let error = Foundation::parse(&value)
            .expect_err("an empty security-group list must fail")
            .to_string();

        assert_eq!(
            error,
            format!("{DEFAULT_CONFIG_PARAMETER} field runtimeSecurityGroupIds must not be empty")
        );
    }

    #[test]
    fn foundation_reports_the_parameter_that_supplied_an_invalid_contract() {
        let error = Foundation::parse_from("/custom/runtime/config", "{}")
            .expect_err("an incomplete contract must fail")
            .to_string();

        assert!(error.contains("/custom/runtime/config"), "{error}");
    }

    #[test]
    fn foundation_rejects_invalid_storage_and_network_identifiers() {
        let value = CONFIG
            .replace(
                r#""s3Bucket": "stash-runtime-tests""#,
                r#""s3Bucket": "not/a/bucket""#,
            )
            .replace(
                r#""subnetIds": ["subnet-a", "subnet-b"]"#,
                r#""subnetIds": ["vpc-a"]"#,
            );

        let error = Foundation::parse(&value)
            .expect_err("invalid infrastructure identifiers must fail")
            .to_string();

        assert!(error.contains("subnetIds"), "{error}");
    }

    #[test]
    fn runtime_client_tokens_match_the_service_constraint() {
        let token = unique_token("stash-runtime");

        assert!(token.len() <= 257, "{token}");
        assert!(
            token
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-'),
            "{token}"
        );
        assert!(!token.starts_with('-'), "{token}");
        assert!(!token.ends_with('-'), "{token}");
    }

    #[test]
    fn stale_cleanup_requires_the_runtime_memory_name_and_description() {
        assert!(is_runtime_test_memory(
            "stash_ci_runtime_123_linux_x86_64",
            Some(RUNTIME_MEMORY_DESCRIPTION)
        ));
        assert!(!is_runtime_test_memory(
            "stash_ci_runtime_customer",
            Some("customer Memory")
        ));
        assert!(!is_runtime_test_memory(
            "stash_ci_123_linux_x86_64",
            Some(RUNTIME_MEMORY_DESCRIPTION)
        ));
    }

    #[test]
    fn s3_cleanup_rejects_a_partial_delete_response() {
        let error = require_complete_s3_delete(1, "sessions/stash-runtime-e2e-test/")
            .expect_err("a successful response with per-object errors must fail cleanup")
            .to_string();

        assert!(error.contains("1 per-object deletion error"), "{error}");
    }

    #[test]
    fn accepts_the_deployed_s3_files_access_point_arn_shape() {
        let result = require_s3_files_access_point_arn(
            "s3FilesAccessPointArn",
            "arn:aws:s3files:us-east-1:123456789012:file-system/fs-123/access-point/fsap-456",
            "us-east-1",
        );

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn rejects_an_s3_files_file_system_arn_without_an_access_point() {
        let error = require_s3_files_access_point_arn(
            "s3FilesAccessPointArn",
            "arn:aws:s3files:us-east-1:123456789012:file-system/fs-123",
            "us-east-1",
        )
        .expect_err("a file-system ARN is not an access-point ARN")
        .to_string();

        assert!(error.contains("access point"), "{error}");
    }

    #[tokio::test]
    async fn s3_cleanup_rejects_sessions_outside_the_runtime_test_namespace() {
        let foundation = Foundation::parse(CONFIG).expect("valid foundation");
        let sdk = aws_config::SdkConfig::builder().build();

        let error = foundation
            .cleanup_s3fs_session(&sdk, "customer-session")
            .await
            .expect_err("cleanup must reject a session that the Runtime tests do not own")
            .to_string();

        assert!(error.contains("refusing S3 cleanup"), "{error}");
        assert!(error.contains("stash-runtime-e2e-"), "{error}");
    }
}
