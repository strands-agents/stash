use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use stash_backend::{
    BackendError, BackendId, Cursor, EventId, ListRequest, NOTE_KEY, NamespaceScope, NoteCopy,
    Page, Result, Scored, SearchRequest, TrajectoryBatch, at_epoch_secs,
};
use stash_backend::{RestClient, api};

use crate::model::MemoryRecord;
use crate::ops::{
    BATCH_CREATE_MEMORY_RECORDS, BATCH_UPDATE_MEMORY_RECORDS, CREATE_EVENT, GET_MEMORY_RECORD,
    LIST_MEMORY_RECORDS, MemoryOps, RETRIEVE_MEMORY_RECORDS, wire,
};

/// The Memory API's REST paths over HTTP, below the client's URL, for an auth
/// that the AWS SDK cannot send.
pub struct HttpMemoryOps {
    client: Arc<RestClient>,
    memory_id: String,
}

impl HttpMemoryOps {
    pub fn new(client: Arc<RestClient>, memory_id: impl Into<String>) -> Self {
        HttpMemoryOps {
            client,
            memory_id: memory_id.into(),
        }
    }

    /// The path for one Memory operation.
    fn path(&self, suffix: &str) -> String {
        format!("/memories/{}{suffix}", self.memory_id)
    }

    fn scoped_body(scope: &NamespaceScope) -> Map<String, Value> {
        let mut body = Map::new();
        let (key, value) = wire::scoped(scope);
        body.insert(key, value);
        body
    }
}

/// `ListMemoryRecords`.
const RECORDS: &str = "/memoryRecords";
/// `GetMemoryRecord`.
const RECORD: &str = "/memoryRecord";
/// `RetrieveMemoryRecords`.
const RETRIEVE: &str = "/retrieve";
/// `CreateEvent`.
const EVENTS: &str = "/events";
/// `BatchCreateMemoryRecords`.
const BATCH_CREATE: &str = "/memoryRecords/batchCreate";
/// `BatchUpdateMemoryRecords`.
const BATCH_UPDATE: &str = "/memoryRecords/batchUpdate";

#[async_trait]
impl MemoryOps for HttpMemoryOps {
    async fn list_records(&self, req: &ListRequest) -> Result<Page<MemoryRecord>> {
        let mut body = Self::scoped_body(&req.scope);
        if let Some(limit) = req.limit {
            body.insert(wire::MAX_RESULTS.to_string(), json!(limit.get()));
        }
        if let Some(cursor) = &req.cursor {
            body.insert(
                wire::NEXT_TOKEN.to_string(),
                Value::String(cursor.as_str().to_string()),
            );
        }
        if !req.filters.is_empty() {
            body.insert(
                wire::METADATA_FILTERS.to_string(),
                wire::filters(&req.filters),
            );
        }

        let response = api(
            LIST_MEMORY_RECORDS,
            self.client.post(&self.path(RECORDS), &Value::Object(body)),
        )
        .await?;
        let records = wire::summaries(&response, "list")?
            .iter()
            .map(wire::record)
            .collect::<Result<Vec<_>>>()?;

        Ok(Page {
            items: records,
            next: response
                .get(wire::NEXT_TOKEN)
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(Cursor::new),
        })
    }

    async fn get_record(&self, id: &str) -> Result<MemoryRecord> {
        let response = api(
            GET_MEMORY_RECORD,
            self.client.get(&self.path(&format!("{RECORD}/{id}"))),
        )
        .await?;
        wire::record(
            response
                .get(wire::RECORD)
                .ok_or_else(|| BackendError::malformed("memory record missing content"))?,
        )
    }

    async fn retrieve_records(&self, request: &SearchRequest) -> Result<Vec<Scored<MemoryRecord>>> {
        let top_k = request.limit.get();
        let mut body = Self::scoped_body(&request.scope);
        let mut criteria = Map::new();
        criteria.insert(
            wire::SEARCH_QUERY.to_string(),
            Value::String(request.query.clone()),
        );
        criteria.insert(wire::TOP_K.to_string(), json!(top_k));
        if !request.filters.is_empty() {
            criteria.insert(
                wire::METADATA_FILTERS.to_string(),
                wire::filters(&request.filters),
            );
        }
        body.insert(wire::SEARCH_CRITERIA.to_string(), Value::Object(criteria));

        let response = api(
            RETRIEVE_MEMORY_RECORDS,
            self.client.post(&self.path(RETRIEVE), &Value::Object(body)),
        )
        .await?;
        wire::summaries(&response, "search")?
            .iter()
            .take(top_k)
            .map(|summary| {
                Ok(Scored {
                    item: wire::record(summary)?,
                    score: summary.get(wire::SCORE).and_then(Value::as_f64),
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
        let body = wire::object([
            (wire::ACTOR_ID, Value::String(actor.to_string())),
            (
                wire::SESSION_ID,
                Value::String(batch.session.as_str().to_string()),
            ),
            (wire::EVENT_TIMESTAMP, json!(at_epoch_secs(at))),
            (wire::CLIENT_TOKEN, Value::String(client_token.to_string())),
            (
                wire::PAYLOAD,
                Value::Array(wire::event_payload(&batch.turns)),
            ),
        ]);

        let response = api(CREATE_EVENT, self.client.post(&self.path(EVENTS), &body)).await?;
        wire::event_id(&response)
    }

    async fn create_record(
        &self,
        namespace: &str,
        token: &str,
        note: &NoteCopy,
    ) -> Result<BackendId> {
        let id = (wire::REQUEST_IDENTIFIER, token);
        let body = wire::object([
            (wire::CLIENT_TOKEN, Value::String(token.to_string())),
            (wire::RECORDS, json!([note_record(id, namespace, note)])),
        ]);
        self.one_record(BATCH_CREATE_MEMORY_RECORDS, BATCH_CREATE, &body)
            .await
    }

    async fn update_record(&self, id: &str, namespace: &str, note: &NoteCopy) -> Result<BackendId> {
        let id = (wire::RECORD_ID, id);
        let body = wire::object([(wire::RECORDS, json!([note_record(id, namespace, note)]))]);
        self.one_record(BATCH_UPDATE_MEMORY_RECORDS, BATCH_UPDATE, &body)
            .await
    }
}

impl HttpMemoryOps {
    /// Post `body`, a batch call for one record, to `suffix` under `api`.
    async fn one_record(&self, api_name: &str, suffix: &str, body: &Value) -> Result<BackendId> {
        let response = api(api_name, self.client.post(&self.path(suffix), body)).await?;
        wire::created(&response)
    }
}

/// The record of `note` in a batch call: `id` names the record, as the
/// field and its value, then the fields that a create and an update both send.
fn note_record((field, id): (&str, &str), namespace: &str, note: &NoteCopy) -> Value {
    let key = wire::object([(wire::STRING_VALUE, Value::String(note.key()))]);
    wire::object([
        (field, Value::String(id.to_string())),
        (wire::NAMESPACES, json!([namespace])),
        (
            wire::CONTENT,
            wire::object([(wire::TEXT, Value::String(note.text.clone()))]),
        ),
        // Epoch seconds, as the SDK sends a timestamp.
        (wire::TIMESTAMP, json!(at_epoch_secs(note.saved_at))),
        (wire::METADATA, wire::object([(NOTE_KEY, key)])),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::testing::build_steps;

    fn ops() -> HttpMemoryOps {
        HttpMemoryOps::new(
            Arc::new(
                RestClient::new(
                    "https://gw.example.invalid",
                    stash_backend::Auth::Anonymous,
                    std::time::Duration::from_secs(5),
                )
                .expect("a valid endpoint"),
            ),
            "mem-abcdefghij",
        )
    }

    #[test]
    fn the_get_path_is_singular_and_the_list_path_is_plural() {
        // Pinned because the two differ by one character and the wrong one 404s.
        let ops = ops();
        assert_eq!(
            ops.path(&format!("{RECORD}/mem-r")),
            "/memories/mem-abcdefghij/memoryRecord/mem-r"
        );
        assert_eq!(ops.path(RECORDS), "/memories/mem-abcdefghij/memoryRecords");
    }

    #[test]
    fn a_read_body_always_carries_a_namespace_filter() {
        // The service rejects a read that names neither field.
        for scope in [
            NamespaceScope::All,
            NamespaceScope::Exact(stash_backend::BackendDirPath::root()),
        ] {
            let body = HttpMemoryOps::scoped_body(&scope);
            assert!(
                body.contains_key(wire::NAMESPACE) || body.contains_key(wire::NAMESPACE_PATH),
                "{scope:?} produced {body:?}"
            );
        }
    }

    /// The HTTP transport to `stub`.
    fn ops_at(stub: &stash_backend::stub::StubEndpoint) -> HttpMemoryOps {
        HttpMemoryOps::new(
            Arc::new(
                RestClient::new(
                    stub.base_url(),
                    stash_backend::Auth::Anonymous,
                    std::time::Duration::from_secs(5),
                )
                .expect("a valid endpoint"),
            ),
            "mem-abcdefghij",
        )
    }

    #[tokio::test]
    async fn the_http_create_posts_one_record_to_batch_create_with_its_time_in_epoch_seconds() {
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({
            "successfulRecords": [{ "memoryRecordId": "record-1", "status": "SUCCEEDED" }],
            "failedRecords": [],
        }))])
        .await;

        let id = ops_at(&stub)
            .create_record("/notes/alice/", "token-1", &build_steps())
            .await
            .unwrap();

        assert_eq!(&*id, "record-1");
        let request = &stub.requests()[0];
        assert_eq!(
            request.path,
            "/memories/mem-abcdefghij/memoryRecords/batchCreate"
        );
        assert_eq!(
            request.json(),
            json!({
                "clientToken": "token-1",
                "records": [{
                    "requestIdentifier": "token-1",
                    "namespaces": ["/notes/alice/"],
                    "content": { "text": "# Build steps\n\n## Key facts\n- Run `make lint`.\n" },
                    "timestamp": 1_794_700_800.0,
                    "metadata": { "stash_key": { "stringValue": "3f9c0d:build-steps" } },
                }],
            })
        );
    }

    #[tokio::test]
    async fn the_http_update_posts_one_record_to_batch_update() {
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({
            "successfulRecords": [{ "memoryRecordId": "record-1", "status": "SUCCEEDED" }],
            "failedRecords": [],
        }))])
        .await;

        let id = ops_at(&stub)
            .update_record("record-1", "/notes/alice/", &build_steps())
            .await
            .unwrap();

        assert_eq!(&*id, "record-1");
        let request = &stub.requests()[0];
        assert_eq!(
            request.path,
            "/memories/mem-abcdefghij/memoryRecords/batchUpdate"
        );
        assert_eq!(
            request.json(),
            json!({
                "records": [{
                    "memoryRecordId": "record-1",
                    "namespaces": ["/notes/alice/"],
                    "content": { "text": "# Build steps\n\n## Key facts\n- Run `make lint`.\n" },
                    "timestamp": 1_794_700_800.0,
                    "metadata": { "stash_key": { "stringValue": "3f9c0d:build-steps" } },
                }],
            }),
            "no clientToken: the API takes none"
        );
    }

    #[tokio::test]
    async fn the_six_apis_are_the_names_of_the_requests_as_the_sdk_transport_names_them() {
        use stash_backend::SessionId;
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let (spans, _guard) = stash_backend::spans::capture();
        let stub = StubEndpoint::serving(vec![StubResponse::status(503, "{}"); 6]).await;
        let ops = ops_at(&stub);
        let request = SearchRequest::new("q", NamespaceScope::All, std::num::NonZeroUsize::MIN);
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());

        ops.list_records(&ListRequest::new()).await.unwrap_err();
        ops.get_record("r-1").await.unwrap_err();
        ops.retrieve_records(&request).await.unwrap_err();
        ops.append_event("alice", "token", SystemTime::UNIX_EPOCH, &batch)
            .await
            .unwrap_err();
        ops.create_record("/notes/alice/", "token", &build_steps())
            .await
            .unwrap_err();
        ops.update_record("record-1", "/notes/alice/", &build_steps())
            .await
            .unwrap_err();

        let apis: Vec<_> = spans
            .take_named("request")
            .iter()
            .map(|span| span.inherited("stash.source.operation").unwrap().to_owned())
            .collect();
        assert_eq!(
            apis,
            [
                "ListMemoryRecords",
                "GetMemoryRecord",
                "RetrieveMemoryRecords",
                "CreateEvent",
                "BatchCreateMemoryRecords",
                "BatchUpdateMemoryRecords"
            ]
        );
    }
}
