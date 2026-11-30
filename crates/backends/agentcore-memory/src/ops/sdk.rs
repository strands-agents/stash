use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_config::SdkConfig;
use aws_sdk_bedrockagentcore::Client;
use aws_sdk_bedrockagentcore::config::retry::RetryConfig;
use aws_sdk_bedrockagentcore::types::{
    Content as AcmContent, Conversational, MemoryContent, MemoryMetadataFilterExpression,
    MemoryRecordCreateInput, MemoryRecordLeftExpression, MemoryRecordMetadataValue,
    MemoryRecordOperatorType, MemoryRecordOutput, MemoryRecordRightExpression,
    MemoryRecordUpdateInput, PayloadType, Role as AcmRole, SearchCriteria,
};
use aws_smithy_http_client::proxy::ProxyConfig;
use aws_smithy_http_client::tls::rustls_provider::CryptoMode;
use aws_smithy_http_client::{Builder as HttpClientBuilder, ConnectorBuilder, tls};
use aws_smithy_runtime_api::client::result::SdkError;
use aws_smithy_runtime_api::http::Response;
use aws_smithy_types::DateTime;
use aws_smithy_types::error::metadata::ProvideErrorMetadata;
use aws_smithy_types::timeout::TimeoutConfig;
use stash_backend::{
    ATTEMPT_TIMEOUT, BackendError, BackendId, Cursor, EventId, ListRequest, NOTE_KEY, NoteCopy,
    Page, Result, Role, Scored, SearchRequest, Timestamp, TrajectoryBatch, UNSENT, at_epoch_secs,
    from_epoch_secs, observed_request_with,
};

use crate::error::backend_error;
use crate::model::{MemoryRecord, MetadataBag, MetadataValue, RecordType, StrategyType};
use crate::ops::{
    BATCH_CREATE_MEMORY_RECORDS, BATCH_UPDATE_MEMORY_RECORDS, CREATE_EVENT, FilterOp, FilterValue,
    GET_MEMORY_RECORD, LIST_MEMORY_RECORDS, MemoryOps, MetadataFilter, NamespaceFilter,
    RETRIEVE_MEMORY_RECORDS, created, one_namespace,
};

/// How long the client keeps a connection that no call is using. It is shorter
/// than [`ATTEMPT_TIMEOUT`], so a retry cannot take the connection that the
/// call before it timed out on: by then the pool has dropped it, and the retry
/// opens a new one. The endpoint speaks HTTP/2, where every call of a client
/// shares one connection, so a connection that accepts and then stops
/// answering would otherwise time out every retry
/// (`the_pool_drops_a_connection_before_a_retry_can_take_it`).
///
/// The cost: a call that comes more than this after the one before it opens a
/// new connection, and pays a TCP connect and a TLS handshake for it.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The settings that keep a retry off a connection that stalled. The default
/// client of the SDK reads the proxy of the environment, so this one does too:
/// without it, a host that reaches AWS only through a proxy loses every call
/// (`the_connector_carries_the_pool_limit_and_the_proxy_of_the_environment`).
fn pooled<T>(connector: ConnectorBuilder<T>) -> ConnectorBuilder<T> {
    connector
        .proxy_config(ProxyConfig::from_env())
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
}

const MAX_LIST_PAGE_SIZE: i32 = 100;
const MAX_SEARCH_RESULTS: i32 = 100;

pub struct SdkMemoryOps {
    memory_id: String,
    client: Client,
}

impl SdkMemoryOps {
    /// A client over `config` with the SDK's own retry turned off: the backend
    /// retries every call itself, and leaving the SDK's standard mode on too would
    /// multiply the attempts — and retry this transport more than the HTTP one.
    /// Each call has the `ATTEMPT_TIMEOUT` limit, because the SDK sets no limit on
    /// the wait for a response; `Mounted` then retries a call that timed out.
    /// `endpoint_url` replaces the endpoint that `config` resolved.
    pub fn new(
        config: &SdkConfig,
        memory_id: impl Into<String>,
        endpoint_url: Option<&str>,
    ) -> Self {
        // This follows `default_https_client` of `aws-smithy-runtime`, which
        // builds the client that this one replaces, so it calls the same hidden
        // function. The pool lives in the connector, so `pooled` sets the idle
        // limit and the proxy there.
        let http_client =
            HttpClientBuilder::new().build_with_connector_fn(|settings, components| {
                let mut connector = pooled(
                    ConnectorBuilder::default()
                        // The provider that the default client of the SDK uses,
                        // so this one adds no second TLS stack.
                        .tls_provider(tls::Provider::Rustls(CryptoMode::AwsLc)),
                );
                connector.set_connector_settings(settings.cloned());
                if let Some(components) = components {
                    connector.set_sleep_impl(components.sleep_impl());
                }
                connector.build()
            });
        // The builder keeps each timeout of `config` that this one leaves unset,
        // such as the connect timeout.
        let mut config = aws_sdk_bedrockagentcore::config::Builder::from(config)
            .http_client(http_client)
            .retry_config(RetryConfig::disabled())
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(ATTEMPT_TIMEOUT)
                    .build(),
            );
        // `set_endpoint_url(None)` would unset an endpoint that `config` took
        // from the environment or the profile.
        if let Some(url) = endpoint_url {
            config.set_endpoint_url(Some(url.to_string()));
        }
        SdkMemoryOps {
            memory_id: memory_id.into(),
            client: Client::from_conf(config.build()),
        }
    }
}

#[async_trait]
impl MemoryOps for SdkMemoryOps {
    async fn list_records(&self, req: &ListRequest) -> Result<Page<MemoryRecord>> {
        let request = self.client.list_memory_records().memory_id(&self.memory_id);
        let mut request = match NamespaceFilter::of(&req.scope) {
            NamespaceFilter::Exact(ns) => request.namespace(ns),
            NamespaceFilter::Path(ns) => request.namespace_path(ns),
        };
        if let Some(limit) = req.limit {
            request = request.max_results(i32::try_from(limit.get()).unwrap_or(MAX_LIST_PAGE_SIZE));
        }
        if let Some(cursor) = &req.cursor {
            request = request.next_token(cursor.as_str());
        }
        for filter in &req.filters {
            request = request.metadata_filters(filter_expression(filter)?);
        }

        let output = Box::pin(sent(LIST_MEMORY_RECORDS, request.send())).await?;

        let records = output
            .memory_record_summaries()
            .iter()
            .map(|summary| {
                record_of(
                    summary.memory_record_id(),
                    summary.namespaces(),
                    summary.content(),
                    summary.metadata(),
                    Some(summary.created_at()),
                )
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Page {
            items: records,
            next: output.next_token().map(Cursor::new),
        })
    }

    async fn get_record(&self, id: &str) -> Result<MemoryRecord> {
        let output = Box::pin(sent(
            GET_MEMORY_RECORD,
            self.client
                .get_memory_record()
                .memory_id(&self.memory_id)
                .memory_record_id(id)
                .send(),
        ))
        .await?;

        let record = output
            .memory_record()
            .ok_or_else(|| BackendError::malformed("memory record missing content"))?;
        record_of(
            record.memory_record_id(),
            record.namespaces(),
            record.content(),
            record.metadata(),
            Some(record.created_at()),
        )
    }

    async fn retrieve_records(&self, request: &SearchRequest) -> Result<Vec<Scored<MemoryRecord>>> {
        let top_k = request.limit.get();
        let mut criteria = SearchCriteria::builder()
            .search_query(&request.query)
            .top_k(i32::try_from(top_k).unwrap_or(MAX_SEARCH_RESULTS));
        for filter in &request.filters {
            criteria = criteria.metadata_filters(filter_expression(filter)?);
        }
        let criteria = criteria
            .build()
            .map_err(|e| BackendError::validation().with_code(e.to_string()))?;

        let retrieve = self
            .client
            .retrieve_memory_records()
            .memory_id(&self.memory_id)
            .search_criteria(criteria);
        let retrieve = match NamespaceFilter::of(&request.scope) {
            NamespaceFilter::Exact(ns) => retrieve.namespace(ns),
            NamespaceFilter::Path(ns) => retrieve.namespace_path(ns),
        };

        let output = Box::pin(sent(RETRIEVE_MEMORY_RECORDS, retrieve.send())).await?;

        output
            .memory_record_summaries()
            .iter()
            .take(top_k)
            .map(|summary| {
                Ok(Scored {
                    item: record_of(
                        summary.memory_record_id(),
                        summary.namespaces(),
                        summary.content(),
                        summary.metadata(),
                        Some(summary.created_at()),
                    )?,
                    score: summary.score(),
                })
            })
            .collect()
    }

    async fn append_event(
        &self,
        actor: &str,
        client_token: &str,
        at: SystemTime,
        batch: &TrajectoryBatch,
    ) -> Result<EventId> {
        let payload = batch
            .turns
            .iter()
            .map(|event| {
                Conversational::builder()
                    .content(AcmContent::Text(event.text.clone()))
                    .role(acm_role(event.role))
                    .build()
                    .map(PayloadType::Conversational)
                    .map_err(|error| BackendError::validation().with_code(error.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;

        let output = Box::pin(sent(
            CREATE_EVENT,
            self.client
                .create_event()
                .memory_id(&self.memory_id)
                .actor_id(actor)
                .session_id(batch.session.as_str())
                .event_timestamp(DateTime::from_secs_f64(at_epoch_secs(at)))
                .set_payload(Some(payload))
                .client_token(client_token)
                .send(),
        ))
        .await?;

        output
            .event()
            .map(|e| EventId::from(e.event_id()))
            .ok_or_else(|| BackendError::malformed("create_event response missing event id"))
    }

    async fn create_record(
        &self,
        namespace: &str,
        token: &str,
        note: &NoteCopy,
    ) -> Result<BackendId> {
        let (content, timestamp, key) = note_fields(note);
        let record = MemoryRecordCreateInput::builder()
            .request_identifier(token)
            .namespaces(namespace)
            .content(content)
            .timestamp(timestamp)
            .metadata(NOTE_KEY, key)
            .build()
            .map_err(|error| BackendError::validation().with_code(error.to_string()))?;

        let output = Box::pin(sent(
            BATCH_CREATE_MEMORY_RECORDS,
            // The SDK makes a new token for a call that names none.
            self.client
                .batch_create_memory_records()
                .memory_id(&self.memory_id)
                .records(record)
                .client_token(token)
                .send(),
        ))
        .await?;
        one_record(output.failed_records(), output.successful_records())
    }

    async fn update_record(&self, id: &str, namespace: &str, note: &NoteCopy) -> Result<BackendId> {
        let (content, timestamp, key) = note_fields(note);
        let record = MemoryRecordUpdateInput::builder()
            .memory_record_id(id)
            .namespaces(namespace)
            .content(content)
            .timestamp(timestamp)
            .metadata(NOTE_KEY, key)
            .build()
            .map_err(|error| BackendError::validation().with_code(error.to_string()))?;

        let output = Box::pin(sent(
            BATCH_UPDATE_MEMORY_RECORDS,
            self.client
                .batch_update_memory_records()
                .memory_id(&self.memory_id)
                .records(record)
                .send(),
        ))
        .await?;
        one_record(output.failed_records(), output.successful_records())
    }
}

/// The text, the time, and the `stash_key` of the record of `note`, which a
/// create and an update both send.
fn note_fields(note: &NoteCopy) -> (MemoryContent, DateTime, MemoryRecordMetadataValue) {
    (
        MemoryContent::Text(note.text.clone()),
        DateTime::from_secs_f64(at_epoch_secs(note.saved_at)),
        MemoryRecordMetadataValue::StringValue(note.key()),
    )
}

/// The record that a batch call for one record gave.
fn one_record(
    failed: &[MemoryRecordOutput],
    succeeded: &[MemoryRecordOutput],
) -> Result<BackendId> {
    let failed = failed
        .first()
        .map(|failed| (failed.error_code(), failed.error_message()));
    let made: Vec<&str> = succeeded
        .iter()
        .map(|record| record.memory_record_id())
        .collect();
    created(failed, &made)
}

/// Sends one request with the SDK, in a `request` span. The SDK retry is off,
/// so each call is one request. A request that never left (it could not be built
/// or signed) ends its span as `unsent`, and no point is counted for it.
async fn sent<T, E>(
    api: &str,
    request: impl Future<Output = std::result::Result<T, SdkError<E, Response>>>,
) -> Result<T>
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    observed_request_with(
        api,
        async {
            request
                .await
                .map_err(|error| (never_left(&error), backend_error(error)))
        },
        |(unsent, error)| if *unsent { UNSENT } else { error.kind.label() },
    )
    .await
    .map_err(|(_, error)| error)
}

/// Whether `error` happened before any byte went to the service: the request
/// could not be built, or the connector failed for a reason that is not the
/// network (no credentials, an endpoint that does not resolve).
///
/// This is a heuristic. The SDK reports a failure of the identity or of the
/// endpoint as a connector error of the kind `other`, and the network failures as
/// `io` or `timeout`; a failure that the SDK files under `other` for another reason
/// is not counted as a request.
fn never_left<E>(error: &SdkError<E, Response>) -> bool {
    match error {
        SdkError::ConstructionFailure(_) => true,
        SdkError::DispatchFailure(failure) => failure
            .as_connector_error()
            .is_some_and(|connector| connector.is_other()),
        _ => false,
    }
}

/// Translate a backend-neutral [`MetadataFilter`] into the SDK's filter
/// expression. Generic over key/op/value so any predicate the service accepts
/// crosses unchanged; the config layer decides which are exposed.
fn filter_expression(filter: &MetadataFilter) -> Result<MemoryMetadataFilterExpression> {
    let value = match &filter.value {
        // System timestamps compare as epoch numbers: the service rejects a
        // `dateTimeValue` under a comparison operator ("requires numberValue").
        FilterValue::DateTime(secs) => MemoryRecordMetadataValue::NumberValue(*secs as f64),
        FilterValue::Number(bits) => MemoryRecordMetadataValue::NumberValue(f64::from_bits(*bits)),
        FilterValue::Text(text) => MemoryRecordMetadataValue::StringValue(text.clone()),
    };
    MemoryMetadataFilterExpression::builder()
        .left(MemoryRecordLeftExpression::MetadataKey(filter.key.clone()))
        .operator(operator(filter.op))
        .right(MemoryRecordRightExpression::MetadataValue(value))
        .build()
        .map_err(|e| BackendError::validation().with_code(e.to_string()))
}

fn operator(op: FilterOp) -> MemoryRecordOperatorType {
    match op {
        FilterOp::GreaterThan => MemoryRecordOperatorType::GreaterThan,
        FilterOp::GreaterThanOrEquals => MemoryRecordOperatorType::GreaterThanOrEquals,
        FilterOp::LessThan => MemoryRecordOperatorType::LessThan,
        FilterOp::LessThanOrEquals => MemoryRecordOperatorType::LessThanOrEquals,
        FilterOp::Equals => MemoryRecordOperatorType::EqualsTo,
    }
}

fn record_of(
    id: &str,
    namespaces: &[String],
    content: Option<&MemoryContent>,
    metadata: Option<&HashMap<String, MemoryRecordMetadataValue>>,
    created_at: Option<&DateTime>,
) -> Result<MemoryRecord> {
    let text = content
        .ok_or_else(|| BackendError::malformed(format!("memory record {id} has no content")))?
        .as_text()
        .map_err(|_| BackendError::malformed("memory record content is not text"))?
        .clone();

    let metadata = metadata.map(metadata_bag).unwrap_or_default();
    Ok(MemoryRecord {
        id: id.to_string(),
        namespace: one_namespace(namespaces.iter().map(String::as_str))?,
        text,
        strategy_type: StrategyType::of(&metadata),
        record_type: RecordType::of(&metadata),
        metadata,
        created_at: created_at.map(|at| Timestamp(record_time(at))),
    })
}

fn metadata_bag(metadata: &HashMap<String, MemoryRecordMetadataValue>) -> MetadataBag {
    metadata
        .iter()
        .map(|(key, value)| {
            let value = match value {
                MemoryRecordMetadataValue::DateTimeValue(at) => {
                    MetadataValue::DateTime(record_time(at))
                }
                MemoryRecordMetadataValue::NumberValue(n) => MetadataValue::Number(*n),
                MemoryRecordMetadataValue::StringValue(s) => MetadataValue::Text(s.clone()),
                MemoryRecordMetadataValue::StringListValue(v) => MetadataValue::TextList(v.clone()),
                _ => MetadataValue::Unknown,
            };
            (key.clone(), value)
        })
        .collect()
}

fn record_time(at: &DateTime) -> SystemTime {
    from_epoch_secs(at.as_secs_f64())
}

fn acm_role(role: Role) -> AcmRole {
    match role {
        Role::User => AcmRole::User,
        Role::Assistant => AcmRole::Assistant,
        Role::Tool => AcmRole::Tool,
        Role::Other => AcmRole::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sdk_makes_one_attempt_per_call() {
        // A loaded `SdkConfig` carries the SDK's standard retry (3 attempts);
        // under the backend's own retry that would square the attempt count.
        let loaded = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .retry_config(RetryConfig::standard())
            .build();
        let ops = SdkMemoryOps::new(&loaded, "mem-1", None);
        assert_eq!(
            ops.client
                .config()
                .retry_config()
                .map(RetryConfig::max_attempts),
            Some(1)
        );
    }

    /// The pool drops a connection once it has been idle for longer than
    /// `POOL_IDLE_TIMEOUT`. A call that times out has held its connection for
    /// `ATTEMPT_TIMEOUT`, so the retry after it finds the connection already
    /// dropped only while this order holds.
    #[test]
    fn the_pool_drops_a_connection_before_a_retry_can_take_it() {
        assert!(
            POOL_IDLE_TIMEOUT < ATTEMPT_TIMEOUT,
            "a retry would take the connection that stalled: idle {POOL_IDLE_TIMEOUT:?}, \
             attempt {ATTEMPT_TIMEOUT:?}"
        );
    }

    /// The connector carries both settings. Neither is readable from the built
    /// client, so the test reads them where they are set.
    #[test]
    fn the_connector_carries_the_pool_limit_and_the_proxy_of_the_environment() {
        let plain: ConnectorBuilder = ConnectorBuilder::default();

        let shown = format!("{:?}", pooled(plain));

        assert!(shown.contains("FromEnvironment"), "no proxy: {shown}");
        assert!(
            shown.contains(&format!("{POOL_IDLE_TIMEOUT:?}")),
            "no pool limit: {shown}"
        );
    }

    /// Without the client of this module, the SDK falls back to its own, whose
    /// pool keeps a connection far longer than `ATTEMPT_TIMEOUT`.
    #[test]
    fn each_call_goes_through_the_clients_own_pool_not_the_sdk_default() {
        let loaded = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .build();

        let ops = SdkMemoryOps::new(&loaded, "mem-1", None);

        assert!(ops.client.config().http_client().is_some());
    }

    #[test]
    fn each_call_has_the_attempt_time_limit_and_keeps_the_connect_time_limit() {
        let connect = std::time::Duration::from_millis(3100);
        let loaded = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .timeout_config(TimeoutConfig::builder().connect_timeout(connect).build())
            .build();
        let ops = SdkMemoryOps::new(&loaded, "mem-1", None);

        let timeouts = ops.client.config().timeout_config().unwrap();
        assert_eq!(timeouts.operation_timeout(), Some(ATTEMPT_TIMEOUT));
        assert_eq!(timeouts.connect_timeout(), Some(connect));
    }

    #[tokio::test]
    async fn an_endpoint_url_takes_each_call_with_its_path_as_a_prefix_signed_for_the_region() {
        use aws_sdk_bedrockagentcore::config::{Credentials, Region, SharedCredentialsProvider};
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let stub = StubEndpoint::serving(vec![StubResponse::json(
            serde_json::json!({ "memoryRecordSummaries": [] }),
        )])
        .await;
        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "AKID", "secret", None, None, "test",
            )))
            .build();
        let url = format!("{}/mcp/stashmem", stub.base_url());
        let ops = SdkMemoryOps::new(&config, "mem-1", Some(&url));

        ops.list_records(&ListRequest::new()).await.unwrap();

        let request = &stub.requests()[0];
        assert_eq!(request.path, "/mcp/stashmem/memories/mem-1/memoryRecords");
        let authorization = request.header("authorization").unwrap_or_default();
        assert!(
            authorization.contains("/us-west-2/bedrock-agentcore/aws4_request"),
            "{authorization}"
        );
    }

    #[tokio::test]
    async fn each_sdk_send_is_one_request_span_and_a_failed_one_ends_with_its_kind() {
        use aws_sdk_bedrockagentcore::config::{Credentials, Region, SharedCredentialsProvider};
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let (spans, _guard) = stash_backend::spans::capture();
        let stub = StubEndpoint::serving(vec![
            StubResponse::json(serde_json::json!({ "memoryRecordSummaries": [] })),
            StubResponse::status(503, "{}"),
        ])
        .await;
        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .endpoint_url(stub.base_url())
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "AKID", "secret", None, None, "test",
            )))
            .build();
        let ops = SdkMemoryOps::new(&config, "mem-1", None);

        ops.list_records(&ListRequest::new()).await.unwrap();
        ops.list_records(&ListRequest::new()).await.unwrap_err();

        let requests = spans.take_named("request");
        let outcomes: Vec<_> = requests
            .iter()
            .map(|span| span.field("stash.outcome").unwrap().to_owned())
            .collect();
        assert_eq!(outcomes, ["ok", "unavailable"]);
        assert!(
            requests
                .iter()
                .all(|span| span.field("stash.source.operation") == Some("ListMemoryRecords"))
        );
        assert_eq!(stub.requests().len(), 2, "one request for each send");
    }

    /// Credentials that cannot be loaded: the request is never signed.
    #[derive(Debug)]
    struct NoCredentials;

    impl aws_credential_types::provider::ProvideCredentials for NoCredentials {
        fn provide_credentials<'a>(
            &'a self,
        ) -> aws_credential_types::provider::future::ProvideCredentials<'a>
        where
            Self: 'a,
        {
            aws_credential_types::provider::future::ProvideCredentials::ready(Err(
                aws_credential_types::provider::error::CredentialsError::not_loaded("none"),
            ))
        }
    }

    #[tokio::test]
    async fn a_request_that_could_not_be_signed_never_left_and_ends_its_span_as_unsent() {
        use aws_sdk_bedrockagentcore::config::{Region, SharedCredentialsProvider};
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let (spans, _guard) = stash_backend::spans::capture();
        let stub = StubEndpoint::serving(vec![StubResponse::json(serde_json::json!({}))]).await;
        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .endpoint_url(stub.base_url())
            .credentials_provider(SharedCredentialsProvider::new(NoCredentials))
            .build();
        let ops = SdkMemoryOps::new(&config, "mem-1", None);

        ops.list_records(&ListRequest::new()).await.unwrap_err();

        let requests = spans.take_named("request");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].field("stash.outcome"), Some("unsent"));
        assert!(stub.requests().is_empty(), "nothing reached the server");
    }

    #[tokio::test]
    async fn a_request_that_left_and_met_a_closed_port_still_counts() {
        use aws_sdk_bedrockagentcore::config::{Credentials, Region, SharedCredentialsProvider};

        let (spans, _guard) = stash_backend::spans::capture();
        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .endpoint_url("http://127.0.0.1:1")
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "AKID", "secret", None, None, "test",
            )))
            .build();
        let ops = SdkMemoryOps::new(&config, "mem-1", None);

        ops.list_records(&ListRequest::new()).await.unwrap_err();

        let requests = spans.take_named("request");
        assert_eq!(requests.len(), 1);
        assert_ne!(requests[0].field("stash.outcome"), Some("unsent"));
        assert!(requests[0].field("stash.outcome").is_some());
    }

    /// The SDK transport of the memory `mem-1` to `stub`.
    fn ops_at(stub: &stash_backend::stub::StubEndpoint) -> SdkMemoryOps {
        use aws_sdk_bedrockagentcore::config::{Credentials, Region, SharedCredentialsProvider};

        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .endpoint_url(stub.base_url())
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "AKID", "secret", None, None, "test",
            )))
            .build();
        SdkMemoryOps::new(&config, "mem-1", None)
    }

    /// A response of a batch call that changed the record `record-1`.
    fn record_1() -> stash_backend::stub::StubResponse {
        stash_backend::stub::StubResponse::json(serde_json::json!({
            "successfulRecords": [{ "memoryRecordId": "record-1", "status": "SUCCEEDED" }],
            "failedRecords": [],
        }))
    }

    #[tokio::test]
    async fn a_note_is_one_record_in_its_namespace_with_its_key_and_no_strategy() {
        use serde_json::json;
        use stash_backend::stub::StubEndpoint;

        let stub = StubEndpoint::serving(vec![record_1()]).await;

        let id = ops_at(&stub)
            .create_record(
                "/notes/alice/",
                "token-1",
                &crate::ops::testing::build_steps(),
            )
            .await
            .unwrap();

        assert_eq!(&*id, "record-1");
        let request = &stub.requests()[0];
        assert_eq!(request.path, "/memories/mem-1/memoryRecords/batchCreate");
        let mut body = request.json();
        let timestamp = body["records"][0]["timestamp"].take();
        assert_eq!(timestamp.as_f64(), Some(1_794_700_800.0), "epoch seconds");
        assert_eq!(
            body,
            json!({
                "clientToken": "token-1",
                "records": [{
                    "requestIdentifier": "token-1",
                    "namespaces": ["/notes/alice/"],
                    "content": { "text": "# Build steps\n\n## Key facts\n- Run `make lint`.\n" },
                    "timestamp": null,
                    "metadata": { "stash_key": { "stringValue": "3f9c0d:build-steps" } },
                }],
            }),
            "one record, and no memoryStrategyId"
        );
    }

    #[tokio::test]
    async fn an_upserted_note_with_a_record_id_updates_that_record_with_no_client_token() {
        use serde_json::json;
        use stash_backend::stub::StubEndpoint;

        let stub = StubEndpoint::serving(vec![record_1()]).await;

        let id = ops_at(&stub)
            .update_record(
                "record-1",
                "/notes/alice/",
                &crate::ops::testing::build_steps(),
            )
            .await
            .unwrap();

        assert_eq!(&*id, "record-1");
        let request = &stub.requests()[0];
        assert_eq!(request.path, "/memories/mem-1/memoryRecords/batchUpdate");
        let mut body = request.json();
        let timestamp = body["records"][0]["timestamp"].take();
        assert_eq!(timestamp.as_f64(), Some(1_794_700_800.0), "epoch seconds");
        assert_eq!(
            body,
            json!({
                "records": [{
                    "memoryRecordId": "record-1",
                    "namespaces": ["/notes/alice/"],
                    "content": { "text": "# Build steps\n\n## Key facts\n- Run `make lint`.\n" },
                    "timestamp": null,
                    "metadata": { "stash_key": { "stringValue": "3f9c0d:build-steps" } },
                }],
            }),
            "no clientToken, and no memoryStrategyId"
        );
    }

    #[tokio::test]
    async fn an_update_of_a_missing_record_is_not_found() {
        use stash_backend::BackendErrorKind;
        use stash_backend::stub::{StubEndpoint, StubResponse};

        // The service can tell it in two ways, and both are `NotFound`.
        let stub = StubEndpoint::serving(vec![
            StubResponse::status(404, r#"{"message":"no such record"}"#)
                .with_header("x-amzn-errortype", "ResourceNotFoundException"),
            StubResponse::json(serde_json::json!({
                "successfulRecords": [],
                "failedRecords": [{
                    "memoryRecordId": "gone",
                    "status": "FAILED",
                    "errorCode": 404,
                    "errorMessage": "no such record",
                }],
            })),
        ])
        .await;
        let ops = ops_at(&stub);

        for answer in ["the exception", "the failed record"] {
            let error = ops
                .update_record("gone", "/notes/alice/", &crate::ops::testing::build_steps())
                .await
                .unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::NotFound, "{answer}: {error}");
        }
        assert_eq!(stub.requests().len(), 2, "one request for each update");
    }

    #[tokio::test]
    async fn with_no_endpoint_the_sdk_config_keeps_its_endpoint() {
        use aws_sdk_bedrockagentcore::config::{Credentials, Region, SharedCredentialsProvider};
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let stub = StubEndpoint::serving(vec![StubResponse::json(
            serde_json::json!({ "memoryRecordSummaries": [] }),
        )])
        .await;
        // As `AWS_ENDPOINT_URL` or a profile's `endpoint_url` sets it.
        let config = SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-west-2"))
            .endpoint_url(stub.base_url())
            .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
                "AKID", "secret", None, None, "test",
            )))
            .build();

        SdkMemoryOps::new(&config, "mem-1", None)
            .list_records(&ListRequest::new())
            .await
            .unwrap();

        assert_eq!(stub.requests()[0].path, "/memories/mem-1/memoryRecords");
    }

    #[test]
    fn every_role_maps_without_a_fallback() {
        assert_eq!(acm_role(Role::User), AcmRole::User);
        assert_eq!(acm_role(Role::Assistant), AcmRole::Assistant);
        assert_eq!(acm_role(Role::Tool), AcmRole::Tool);
        assert_eq!(acm_role(Role::Other), AcmRole::Other);
    }

    #[test]
    fn a_datetime_filter_crosses_the_wire_as_a_number_not_a_datetime() {
        use stash_backend::MetadataFilter;
        let filter = MetadataFilter {
            key: "x-amz-agentcore-memory-createdAt".to_string(),
            op: FilterOp::GreaterThan,
            value: FilterValue::DateTime(1_700_000_000),
        };
        let expr = filter_expression(&filter).expect("builds");
        assert!(
            matches!(
                expr.right(),
                Some(MemoryRecordRightExpression::MetadataValue(
                    MemoryRecordMetadataValue::NumberValue(n)
                )) if (*n - 1_700_000_000_f64).abs() < f64::EPSILON
            ),
            "a DateTime filter must be a NumberValue(epoch), got {:?}",
            expr.right()
        );
        assert!(matches!(
            expr.left(),
            Some(MemoryRecordLeftExpression::MetadataKey(k)) if k == "x-amz-agentcore-memory-createdAt"
        ));
    }

    #[test]
    fn a_loosely_typed_metadata_bag_keeps_its_types() {
        let bag = metadata_bag(&HashMap::from([
            (
                "when".to_string(),
                MemoryRecordMetadataValue::DateTimeValue(DateTime::from_secs(1_700_000_000)),
            ),
            (
                "score".to_string(),
                MemoryRecordMetadataValue::NumberValue(2.5),
            ),
            (
                "note".to_string(),
                MemoryRecordMetadataValue::StringValue("hello".to_string()),
            ),
            (
                "labels".to_string(),
                MemoryRecordMetadataValue::StringListValue(vec!["a".to_string()]),
            ),
        ]));

        assert_eq!(
            bag["when"],
            MetadataValue::DateTime(from_epoch_secs(1_700_000_000.0))
        );
        assert_eq!(bag["score"], MetadataValue::Number(2.5));
        assert_eq!(bag["note"], MetadataValue::Text("hello".to_string()));
        assert_eq!(
            bag["labels"],
            MetadataValue::TextList(vec!["a".to_string()])
        );
    }

    #[test]
    fn a_record_without_content_is_malformed() {
        // The API requires `content`; the SDK type does not.
        let err = record_of("record-1", &[], None, None, None).unwrap_err();
        assert_eq!(
            err.code.as_deref(),
            Some("memory record record-1 has no content")
        );
    }

    #[test]
    fn a_namespace_that_cannot_be_a_folder_fails_the_record() {
        let content = MemoryContent::Text("a fact".to_string());
        let error = record_of(
            "record-1",
            &["/actor/..".to_string()],
            Some(&content),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.kind, stash_backend::BackendErrorKind::Malformed);
    }

    #[test]
    fn a_record_keeps_its_namespace_and_the_types_its_metadata_names() {
        let metadata = HashMap::from([
            (
                "x-amz-agentcore-memory-strategyType".to_string(),
                MemoryRecordMetadataValue::StringValue("EPISODIC".to_string()),
            ),
            (
                "x-amz-agentcore-memory-recordType".to_string(),
                MemoryRecordMetadataValue::StringValue("REFLECTION".to_string()),
            ),
        ]);
        let record = record_of(
            "record-1",
            &["/actor/alice".to_string()],
            Some(&MemoryContent::Text("a fact".to_string())),
            Some(&metadata),
            None,
        )
        .expect("valid record");
        assert_eq!(record.namespace.to_string(), "actor/alice");
        assert_eq!(record.strategy_type, Some(StrategyType::Episodic));
        assert_eq!(record.record_type, Some(RecordType::Reflection));
        assert_eq!(record.created_at, None);
    }

    // `MemoryContent::Unknown` — the one shape `as_text` rejects — is
    // `#[non_exhaustive]` and only ever arrives from the wire, so the
    // "content is not text" arm of `record_of` has no constructible input here.

    #[test]
    fn a_text_body_and_its_timestamp_cross_intact() {
        let record = record_of(
            "record-1",
            &[],
            Some(&MemoryContent::Text("a remembered fact".to_string())),
            None,
            Some(&DateTime::from_secs_f64(1_700_000_000.0)),
        )
        .expect("valid record");

        assert_eq!(record.text, "a remembered fact");
        assert_eq!(
            record.created_at,
            Some(Timestamp(from_epoch_secs(1_700_000_000.0)))
        );
        assert_eq!(
            record.namespace,
            stash_backend::BackendDirPath::root(),
            "a record the service listed no namespace for is a root-level one"
        );
    }

    #[test]
    fn a_record_in_several_namespaces_is_filed_under_one() {
        let record = record_of(
            "record-1",
            &["/team".to_string(), "/actor/alice".to_string()],
            Some(&MemoryContent::Text("a fact".to_string())),
            None,
            None,
        )
        .expect("valid record");

        assert_eq!(record.namespace.to_string(), "team");
    }
}
