//! The test resources that stay in an account between runs: the execution role
//! of the per-run gateway, and the test knowledge base with its bucket and its
//! role. [`ensure`] finds each one by its fixed name or creates it, so only the
//! first run in an account waits for the knowledge base to ingest. The names
//! differ from those of the CloudFormation stacks of the CI account, so a run
//! there never changes a resource that CloudFormation owns.

use std::collections::HashMap;
use std::time::Duration;

use aws_sdk_bedrockagent::types::{
    DataSourceConfiguration, DataSourceStatus, DataSourceType, EmbeddingModelType,
    IngestionJobStatus, KnowledgeBaseConfiguration, KnowledgeBaseStatus, KnowledgeBaseType,
    ManagedKnowledgeBaseConfiguration, ManagedKnowledgeBaseConnectorConfiguration,
};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{
    BucketLocationConstraint, CreateBucketConfiguration, PublicAccessBlockConfiguration,
};
use aws_smithy_types::Document;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::provision::{Error, config};

const GATEWAY_ROLE: &str = "stash-e2e-gateway";
/// The role that Bedrock takes to read the bucket and to embed the documents.
const KB_ROLE: &str = "stash-e2e-kb";
const KB_NAME: &str = "stash-e2e-kb";
const DATA_SOURCE: &str = "stash-e2e-kb-s3";
/// The name of the inline policy of each role.
const POLICY: &str = "stash-e2e";

/// The knowledge base holds one document for each `## ` section of this file.
const DECISIONS: &str = include_str!("../../../docs/design/decisions.md");

pub struct Infra {
    pub gateway_role_arn: String,
    pub knowledge_base_id: String,
}

struct Account {
    id: String,
    region: String,
}

impl Account {
    async fn of(sdk: &aws_config::SdkConfig) -> Result<Self, Error> {
        let region = sdk
            .region()
            .ok_or("no AWS region: set AWS_REGION or the region of the profile")?
            .to_string();
        let id = aws_sdk_sts::Client::new(sdk)
            .get_caller_identity()
            .send()
            .await?
            .account()
            .ok_or("GetCallerIdentity returned no account")?
            .to_string();
        Ok(Self { id, region })
    }

    /// A bucket name is global, so it carries the account and the region.
    fn bucket(&self) -> String {
        format!("stash-e2e-kb-{}-{}", self.id, self.region)
    }
}

/// Find or create each resource, and update the policies and the documents to
/// the ones of this tree.
pub async fn ensure(context_graph_id: Option<&str>) -> Result<Infra, Error> {
    let sdk = config().await;
    let account = Account::of(&sdk).await?;
    let iam = aws_sdk_iam::Client::new(&sdk);
    let s3 = aws_sdk_s3::Client::new(&sdk);
    let bedrock = aws_sdk_bedrockagent::Client::new(&sdk);
    let bucket = account.bucket();

    let kb_role = ensure_role(&iam, KB_ROLE, kb_trust(&account), kb_policy(&bucket)).await?;
    ensure_bucket(&s3, &bucket, &account.region).await?;
    let documents = documents();
    for (name, body) in &documents {
        s3.put_object()
            .bucket(&bucket)
            .key(name)
            .content_type("text/markdown")
            .body(ByteStream::from(body.clone().into_bytes()))
            .send()
            .await?;
    }

    let knowledge_base_id = ensure_knowledge_base(&bedrock, &kb_role).await?;
    let data_source = ensure_data_source(&bedrock, &knowledge_base_id, &bucket, &account).await?;
    ensure_ingested(
        &bedrock,
        &knowledge_base_id,
        &data_source,
        &fingerprint(&documents),
    )
    .await?;

    let gateway_role_arn = ensure_role(
        &iam,
        GATEWAY_ROLE,
        gateway_trust(&account),
        gateway_policy(&account, &knowledge_base_id, context_graph_id),
    )
    .await?;
    Ok(Infra {
        gateway_role_arn,
        knowledge_base_id,
    })
}

/// Delete each resource that [`ensure`] creates. A resource that is not there
/// is not an error.
pub async fn teardown() -> Result<(), Error> {
    let sdk = config().await;
    let account = Account::of(&sdk).await?;
    let bedrock = aws_sdk_bedrockagent::Client::new(&sdk);

    if let Some(id) = find_knowledge_base(&bedrock).await? {
        let listed = bedrock
            .list_data_sources()
            .knowledge_base_id(&id)
            .send()
            .await?;
        for source in listed.data_source_summaries() {
            if *source.status() != DataSourceStatus::Deleting {
                bedrock
                    .delete_data_source()
                    .knowledge_base_id(&id)
                    .data_source_id(source.data_source_id())
                    .send()
                    .await?;
            }
        }
        bedrock
            .delete_knowledge_base()
            .knowledge_base_id(&id)
            .send()
            .await?;
        await_knowledge_base_gone(&bedrock, &id).await?;
    }

    remove_bucket(&aws_sdk_s3::Client::new(&sdk), &account.bucket()).await?;

    let iam = aws_sdk_iam::Client::new(&sdk);
    for role in [GATEWAY_ROLE, KB_ROLE] {
        let removed = iam
            .delete_role_policy()
            .role_name(role)
            .policy_name(POLICY)
            .send()
            .await;
        if let Err(e) = removed
            && !e
                .as_service_error()
                .is_some_and(|e| e.is_no_such_entity_exception())
        {
            return Err(e.into());
        }
        let removed = iam.delete_role().role_name(role).send().await;
        if let Err(e) = removed
            && !e
                .as_service_error()
                .is_some_and(|e| e.is_no_such_entity_exception())
        {
            return Err(e.into());
        }
    }
    tracing::info!("deleted the test infra");
    Ok(())
}

/// The documents of the knowledge base, as `(object key, body)`. The key is
/// the document name that a knowledge base search cites.
fn documents() -> Vec<(String, String)> {
    DECISIONS
        .split("\n## ")
        .skip(1)
        .map(|section| {
            let title = section.lines().next().unwrap_or_default().to_lowercase();
            let slug = title
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            (
                format!("stash-decisions-{slug}.md"),
                format!("## {section}"),
            )
        })
        .collect()
}

/// Names the documents in an ingestion job, so that a run ingests again only
/// when the documents change.
fn fingerprint(documents: &[(String, String)]) -> String {
    let mut hash = Sha256::new();
    for (name, body) in documents {
        hash.update(name);
        hash.update([0]);
        hash.update(body);
        hash.update([0]);
    }
    hash.finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Return the ARN of role `name`, after its trust policy and its inline policy
/// are the ones given.
async fn ensure_role(
    iam: &aws_sdk_iam::Client,
    name: &str,
    trust: Value,
    policy: Value,
) -> Result<String, Error> {
    let trust = trust.to_string();
    let arn = match iam.get_role().role_name(name).send().await {
        Ok(got) => {
            iam.update_assume_role_policy()
                .role_name(name)
                .policy_document(&trust)
                .send()
                .await?;
            got.role().map(|role| role.arn().to_string())
        }
        Err(e)
            if e.as_service_error()
                .is_some_and(|e| e.is_no_such_entity_exception()) =>
        {
            tracing::info!("creating role {name}");
            iam.create_role()
                .role_name(name)
                .assume_role_policy_document(&trust)
                .description("Stash end-to-end tests. make test-teardown-infra deletes it.")
                .send()
                .await?
                .role()
                .map(|role| role.arn().to_string())
        }
        Err(e) => return Err(e.into()),
    }
    .ok_or_else(|| format!("IAM returned no role {name}"))?;
    iam.put_role_policy()
        .role_name(name)
        .policy_name(POLICY)
        .policy_document(policy.to_string())
        .send()
        .await?;
    Ok(arn)
}

fn gateway_trust(account: &Account) -> Value {
    let Account { id, region } = account;
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "Service": "bedrock-agentcore.amazonaws.com" },
            "Action": "sts:AssumeRole",
            "Condition": {
                "StringEquals": { "aws:SourceAccount": id },
                "ArnLike": { "aws:SourceArn": format!("arn:aws:bedrock-agentcore:{region}:{id}:gateway/*") },
            },
        }],
    })
}

/// The connector targets of the gateway call their backends as this role: the
/// memory connector checks the memory, the web-search tool belongs to AWS (so
/// `aws` is its account), the knowledge base connector reads the test
/// knowledge base, and the aws-context connector searches the test context
/// graph `context_graph_id` when it is set.
fn gateway_policy(
    account: &Account,
    knowledge_base_id: &str,
    context_graph_id: Option<&str>,
) -> Value {
    let Account { id, region } = account;
    let mut statements = vec![
        json!({
            "Effect": "Allow",
            "Action": "bedrock-agentcore:GetMemory",
            "Resource": format!("arn:aws:bedrock-agentcore:{region}:{id}:memory/*")
        }),
        json!({
            "Effect": "Allow",
            "Action": "bedrock-agentcore:InvokeWebSearch",
            "Resource": format!("arn:aws:bedrock-agentcore:{region}:aws:tool/web-search.v1")
        }),
        json!({
            "Effect": "Allow",
            "Action": ["bedrock:GetKnowledgeBase", "bedrock:Retrieve"],
            "Resource": format!("arn:aws:bedrock:{region}:{id}:knowledge-base/{knowledge_base_id}")
        }),
    ];
    if let Some(graph) = context_graph_id {
        statements.push(json!({
            "Effect": "Allow",
            // AgenticRetrieve searches and walks the graph as its caller. The
            // CDK role that CI uses (`secrets.CI_GATEWAY_ROLE_ARN`) holds these
            // actions on the graph and on its agent context, and a search is
            // refused without them
            // (`the_gateway_policy_names_the_agent_context_of_the_graph`).
            "Action": [
                "context:AgenticRetrieve",
                "context:SearchAgentContext",
                "context:GetContextGraph",
                "context:GetContextGraphData",
                "context:SearchContextGraph",
                "context:TraverseContextGraph",
            ],
            "Resource": [
                format!("arn:aws:context:{region}:{id}:context-graph/{graph}"),
                format!("arn:aws:context:{region}:{id}:agent-context/{graph}"),
            ],
        }));
    }
    json!({ "Version": "2012-10-17", "Statement": statements })
}

fn kb_trust(account: &Account) -> Value {
    let Account { id, region } = account;
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "Service": "bedrock.amazonaws.com" },
            "Action": "sts:AssumeRole",
            "Condition": {
                "StringEquals": { "aws:SourceAccount": id },
                "ArnLike": { "aws:SourceArn": format!("arn:aws:bedrock:{region}:{id}:knowledge-base/*") },
            },
        }],
    })
}

/// The read access of the test-infra stack: the bucket, and the models that
/// embed the documents.
fn kb_policy(bucket: &str) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Action": ["s3:GetObject*", "s3:GetBucket*", "s3:List*"],
                "Resource": [format!("arn:aws:s3:::{bucket}"), format!("arn:aws:s3:::{bucket}/*")],
            },
            {
                "Effect": "Allow",
                "Action": "bedrock:InvokeModel",
                "Resource": ["arn:aws:bedrock:*:*:inference-profile/*", "arn:aws:bedrock:*::foundation-model/*"],
            },
        ],
    })
}

/// Create the bucket if it is not there, and keep it private: each public
/// access block is on, and a request without TLS is refused.
async fn ensure_bucket(s3: &aws_sdk_s3::Client, bucket: &str, region: &str) -> Result<(), Error> {
    let mut create = s3.create_bucket().bucket(bucket);
    // us-east-1 is the default location, and S3 refuses it as a constraint.
    if region != "us-east-1" {
        create = create.create_bucket_configuration(
            CreateBucketConfiguration::builder()
                .location_constraint(BucketLocationConstraint::from(region))
                .build(),
        );
    }
    // In us-east-1, CreateBucket also succeeds on a bucket that the caller owns.
    if let Err(e) = create.send().await
        && !e
            .as_service_error()
            .is_some_and(|e| e.is_bucket_already_owned_by_you())
    {
        return Err(e.into());
    }
    s3.put_public_access_block()
        .bucket(bucket)
        .public_access_block_configuration(
            PublicAccessBlockConfiguration::builder()
                .block_public_acls(true)
                .ignore_public_acls(true)
                .block_public_policy(true)
                .restrict_public_buckets(true)
                .build(),
        )
        .send()
        .await?;
    let tls_only = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Deny",
            "Principal": "*",
            "Action": "s3:*",
            "Resource": [format!("arn:aws:s3:::{bucket}"), format!("arn:aws:s3:::{bucket}/*")],
            "Condition": { "Bool": { "aws:SecureTransport": "false" } },
        }],
    });
    s3.put_bucket_policy()
        .bucket(bucket)
        .policy(tls_only.to_string())
        .send()
        .await?;
    Ok(())
}

async fn remove_bucket(s3: &aws_sdk_s3::Client, bucket: &str) -> Result<(), Error> {
    let listed = match s3.list_objects_v2().bucket(bucket).send().await {
        Ok(listed) => listed,
        Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_bucket()) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    // shortcut: one page of 1000 keys; the bucket holds one object per section.
    for object in listed.contents() {
        if let Some(key) = object.key() {
            s3.delete_object().bucket(bucket).key(key).send().await?;
        }
    }
    s3.delete_bucket().bucket(bucket).send().await?;
    Ok(())
}

async fn find_knowledge_base(
    bedrock: &aws_sdk_bedrockagent::Client,
) -> Result<Option<String>, Error> {
    let summaries = bedrock
        .list_knowledge_bases()
        .into_paginator()
        .items()
        .send()
        .try_collect()
        .await?;
    Ok(summaries
        .iter()
        .find(|kb| kb.name() == KB_NAME)
        .map(|kb| kb.knowledge_base_id().to_string()))
}

async fn ensure_knowledge_base(
    bedrock: &aws_sdk_bedrockagent::Client,
    role_arn: &str,
) -> Result<String, Error> {
    let id = match find_knowledge_base(bedrock).await? {
        Some(id) => id,
        None => create_knowledge_base(bedrock, role_arn).await?,
    };
    for _ in 0..60 {
        let got = bedrock
            .get_knowledge_base()
            .knowledge_base_id(&id)
            .send()
            .await?;
        let kb = got
            .knowledge_base()
            .ok_or("GetKnowledgeBase returned no knowledge base")?;
        match kb.status() {
            KnowledgeBaseStatus::Active => return Ok(id),
            KnowledgeBaseStatus::Creating | KnowledgeBaseStatus::Updating => {
                tracing::info!("knowledge base {id} is {}", kb.status().as_str());
            }
            status => {
                return Err(format!(
                    "knowledge base {id} is {}: {}; run `make test-teardown-infra`, then try again",
                    status.as_str(),
                    kb.failure_reasons().join("; ")
                )
                .into());
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Err(format!("knowledge base {id} did not become ACTIVE within 10 minutes").into())
}

async fn create_knowledge_base(
    bedrock: &aws_sdk_bedrockagent::Client,
    role_arn: &str,
) -> Result<String, Error> {
    let configuration = KnowledgeBaseConfiguration::builder()
        .r#type(KnowledgeBaseType::Managed)
        .managed_knowledge_base_configuration(
            ManagedKnowledgeBaseConfiguration::builder()
                .embedding_model_type(EmbeddingModelType::Managed)
                .build(),
        )
        .build()?;
    let mut attempts = 0;
    loop {
        let created = bedrock
            .create_knowledge_base()
            .name(KB_NAME)
            .role_arn(role_arn)
            .knowledge_base_configuration(configuration.clone())
            .send()
            .await;
        match created {
            Ok(created) => {
                tracing::info!("created knowledge base {KB_NAME}");
                return created
                    .knowledge_base()
                    .map(|kb| kb.knowledge_base_id().to_string())
                    .ok_or_else(|| "CreateKnowledgeBase returned no knowledge base".into());
            }
            // Bedrock cannot take a role that IAM created a few seconds ago.
            Err(e)
                if attempts < 12
                    && e.as_service_error()
                        .is_some_and(|e| e.is_validation_exception()) =>
            {
                attempts += 1;
                tracing::info!("waiting for Bedrock to take role {KB_ROLE}");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn ensure_data_source(
    bedrock: &aws_sdk_bedrockagent::Client,
    knowledge_base_id: &str,
    bucket: &str,
    account: &Account,
) -> Result<String, Error> {
    let listed = bedrock
        .list_data_sources()
        .knowledge_base_id(knowledge_base_id)
        .send()
        .await?;
    let id = match listed
        .data_source_summaries()
        .iter()
        .find(|source| source.name() == DATA_SOURCE)
    {
        Some(source) => source.data_source_id().to_string(),
        None => create_data_source(bedrock, knowledge_base_id, bucket, account).await?,
    };
    // A data source that is still CREATING refuses an ingestion job.
    for _ in 0..60 {
        let got = bedrock
            .get_data_source()
            .knowledge_base_id(knowledge_base_id)
            .data_source_id(&id)
            .send()
            .await?;
        let source = got
            .data_source()
            .ok_or("GetDataSource returned no data source")?;
        match source.status() {
            DataSourceStatus::Available => return Ok(id),
            DataSourceStatus::Creating | DataSourceStatus::Updating => {
                tracing::info!("data source {id} is {}", source.status().as_str());
            }
            status => {
                return Err(format!(
                    "data source {id} is {}: {}; run `make test-teardown-infra`, then try again",
                    status.as_str(),
                    source.failure_reasons().join("; ")
                )
                .into());
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Err(format!("data source {id} did not become AVAILABLE within 5 minutes").into())
}

async fn create_data_source(
    bedrock: &aws_sdk_bedrockagent::Client,
    knowledge_base_id: &str,
    bucket: &str,
    account: &Account,
) -> Result<String, Error> {
    // The connector rejects a missing owner, also for a bucket in the same
    // account.
    let connection = HashMap::from([
        ("bucketName".to_string(), Document::from(bucket)),
        (
            "bucketOwnerAccountId".to_string(),
            Document::from(account.id.as_str()),
        ),
    ]);
    let connector = HashMap::from([
        ("type".to_string(), Document::from("S3")),
        ("version".to_string(), Document::from("1")),
        (
            "connectionConfiguration".to_string(),
            Document::Object(connection),
        ),
    ]);
    let created = bedrock
        .create_data_source()
        .knowledge_base_id(knowledge_base_id)
        .name(DATA_SOURCE)
        .data_source_configuration(
            DataSourceConfiguration::builder()
                .r#type(DataSourceType::ManagedKnowledgeBaseConnector)
                .managed_knowledge_base_connector_configuration(
                    ManagedKnowledgeBaseConnectorConfiguration::builder()
                        .connector_parameters(Document::Object(connector))
                        .build(),
                )
                .build()?,
        )
        .send()
        .await?;
    tracing::info!("created data source {DATA_SOURCE}");
    created
        .data_source()
        .map(|source| source.data_source_id().to_string())
        .ok_or_else(|| "CreateDataSource returned no data source".into())
}

/// Wait for the ingestion job of these documents, and start it if no job has
/// their fingerprint.
async fn ensure_ingested(
    bedrock: &aws_sdk_bedrockagent::Client,
    knowledge_base_id: &str,
    data_source: &str,
    fingerprint: &str,
) -> Result<(), Error> {
    let description = format!("stash-e2e documents {fingerprint}");
    let jobs = bedrock
        .list_ingestion_jobs()
        .knowledge_base_id(knowledge_base_id)
        .data_source_id(data_source)
        .into_paginator()
        .items()
        .send()
        .try_collect()
        .await?;
    let job = match jobs
        .iter()
        .find(|job| job.description() == Some(description.as_str()))
    {
        Some(job) => job.ingestion_job_id().to_string(),
        None => {
            tracing::info!("ingesting the documents into {knowledge_base_id}");
            bedrock
                .start_ingestion_job()
                .knowledge_base_id(knowledge_base_id)
                .data_source_id(data_source)
                .description(&description)
                .send()
                .await?
                .ingestion_job()
                .map(|job| job.ingestion_job_id().to_string())
                .ok_or("StartIngestionJob returned no job")?
        }
    };
    for _ in 0..60 {
        let got = bedrock
            .get_ingestion_job()
            .knowledge_base_id(knowledge_base_id)
            .data_source_id(data_source)
            .ingestion_job_id(&job)
            .send()
            .await?;
        let got = got
            .ingestion_job()
            .ok_or("GetIngestionJob returned no job")?;
        match got.status() {
            IngestionJobStatus::Complete => return Ok(()),
            IngestionJobStatus::Failed | IngestionJobStatus::Stopped => {
                return Err(format!(
                    "ingestion job {job} is {}: {}; run `make test-teardown-infra`, then try again",
                    got.status().as_str(),
                    got.failure_reasons().join("; ")
                )
                .into());
            }
            status => tracing::info!("ingestion job {job} is {}", status.as_str()),
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Err(format!("ingestion job {job} did not complete within 10 minutes").into())
}

async fn await_knowledge_base_gone(
    bedrock: &aws_sdk_bedrockagent::Client,
    id: &str,
) -> Result<(), Error> {
    for _ in 0..60 {
        if find_knowledge_base(bedrock).await?.is_none() {
            return Ok(());
        }
        tracing::info!("knowledge base {id} is deleting");
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    Err(format!("knowledge base {id} was not deleted within 10 minutes").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one statement that grants `AgenticRetrieve` has to name the agent
    /// context of the graph too, or the aws-context test fails with `context:`
    /// in the message of a `DependencyFailedException`.
    #[test]
    fn the_gateway_policy_names_the_agent_context_of_the_graph() {
        let account = Account {
            id: "123456789012".to_string(),
            region: "us-east-1".to_string(),
        };

        let policy = gateway_policy(&account, "kb-1", Some("cg-1"));

        let holds = |value: &Value, wanted: &str| {
            value
                .as_array()
                .is_some_and(|list| list.iter().any(|item| item == wanted))
        };
        let search = policy["Statement"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|statement| holds(&statement["Action"], "context:AgenticRetrieve"))
            .expect("a statement that grants AgenticRetrieve");
        assert!(
            holds(&search["Action"], "context:SearchAgentContext")
                && holds(
                    &search["Resource"],
                    "arn:aws:context:us-east-1:123456789012:agent-context/cg-1"
                ),
            "the role cannot search the agent context: {search}"
        );
    }

    /// `a_knowledge_base_search_through_a_gateway_returns_the_cited_passage`
    /// asks why a hook never exits 2, and expects this document to cite.
    #[test]
    fn the_harness_integration_section_is_a_document_that_holds_the_hook_answer() {
        let documents = documents();
        let (_, body) = documents
            .iter()
            .find(|(name, _)| name == "stash-decisions-harness-integration.md")
            .expect("a document for the Harness integration section");
        assert!(body.starts_with("## Harness integration"));
        assert!(body.contains("try_parse"));
        assert!(
            documents.iter().all(|(_, body)| !body.contains("\n## ")),
            "each document holds one section"
        );
    }
}
