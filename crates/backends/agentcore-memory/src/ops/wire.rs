//! The Memory service's JSON, both directions.

use std::time::SystemTime;

use serde_json::Value;
use stash_backend::{
    BackendDirPath, BackendError, NamespaceScope, Result, Timestamp, Turn, from_epoch_secs,
};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::model::{MemoryRecord, MetadataBag, MetadataValue, RecordType, StrategyType};
use crate::ops::{FilterOp, FilterValue, MetadataFilter, NamespaceFilter, one_namespace};

// Response fields.
pub(crate) const RECORD_SUMMARIES: &str = "memoryRecordSummaries";
pub(crate) const RECORD: &str = "memoryRecord";
pub(crate) const RECORD_ID: &str = "memoryRecordId";
pub(crate) const CONTENT: &str = "content";
pub(crate) const TEXT: &str = "text";
pub(crate) const NAMESPACES: &str = "namespaces";
pub(crate) const CREATED_AT: &str = "createdAt";
pub(crate) const METADATA: &str = "metadata";
pub(crate) const SCORE: &str = "score";
pub(crate) const EVENT: &str = "event";
pub(crate) const EVENT_ID: &str = "eventId";
pub(crate) const SUCCESSFUL_RECORDS: &str = "successfulRecords";
pub(crate) const FAILED_RECORDS: &str = "failedRecords";
pub(crate) const ERROR_CODE: &str = "errorCode";
pub(crate) const ERROR_MESSAGE: &str = "errorMessage";

// Request body fields.
pub(crate) const NEXT_TOKEN: &str = "nextToken";
pub(crate) const MAX_RESULTS: &str = "maxResults";
/// The exact-namespace filter.
pub(crate) const NAMESPACE: &str = "namespace";
/// The recursive namespace filter.
pub(crate) const NAMESPACE_PATH: &str = "namespacePath";
pub(crate) const SEARCH_CRITERIA: &str = "searchCriteria";
pub(crate) const SEARCH_QUERY: &str = "searchQuery";
pub(crate) const TOP_K: &str = "topK";
pub(crate) const METADATA_FILTERS: &str = "metadataFilters";
pub(crate) const ACTOR_ID: &str = "actorId";
pub(crate) const SESSION_ID: &str = "sessionId";
pub(crate) const EVENT_TIMESTAMP: &str = "eventTimestamp";
pub(crate) const PAYLOAD: &str = "payload";
pub(crate) const CLIENT_TOKEN: &str = "clientToken";
pub(crate) const CONVERSATIONAL: &str = "conversational";
pub(crate) const ROLE: &str = "role";
pub(crate) const RECORDS: &str = "records";
pub(crate) const REQUEST_IDENTIFIER: &str = "requestIdentifier";
pub(crate) const TIMESTAMP: &str = "timestamp";
pub(crate) const STRING_VALUE: &str = "stringValue";

// --- Building requests ---

/// A JSON object from field names this module already has as constants.
pub(crate) fn object<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

pub(crate) fn scoped(scope: &NamespaceScope) -> (String, Value) {
    match NamespaceFilter::of(scope) {
        NamespaceFilter::Exact(ns) => (NAMESPACE.to_string(), Value::String(ns)),
        NamespaceFilter::Path(ns) => (NAMESPACE_PATH.to_string(), Value::String(ns)),
    }
}

/// The service's JSON for a metadata filter list, mirroring the SDK's
/// `MemoryMetadataFilterExpression` shape. Generic over key/op/value.
pub(crate) fn filters(filters: &[MetadataFilter]) -> Value {
    Value::Array(
        filters
            .iter()
            .map(|filter| {
                object([
                    (
                        "left",
                        object([("metadataKey", Value::String(filter.key.clone()))]),
                    ),
                    ("operator", Value::String(operator(filter.op).to_string())),
                    (
                        "right",
                        object([("metadataValue", filter_value(&filter.value))]),
                    ),
                ])
            })
            .collect(),
    )
}

fn operator(op: FilterOp) -> &'static str {
    match op {
        FilterOp::GreaterThan => "GREATER_THAN",
        FilterOp::GreaterThanOrEquals => "GREATER_THAN_OR_EQUALS",
        FilterOp::LessThan => "LESS_THAN",
        FilterOp::LessThanOrEquals => "LESS_THAN_OR_EQUALS",
        FilterOp::Equals => "EQUALS_TO",
    }
}

fn filter_value(value: &FilterValue) -> Value {
    match value {
        // A system timestamp compares as an epoch number, as the SDK path sends
        // it: the service refuses a `dateTimeValue` under a comparison operator.
        FilterValue::DateTime(secs) => Value::Object(
            [("numberValue".to_string(), serde_json::json!(*secs))]
                .into_iter()
                .collect(),
        ),
        FilterValue::Number(bits) => Value::Object(
            [(
                "numberValue".to_string(),
                serde_json::json!(f64::from_bits(*bits)),
            )]
            .into_iter()
            .collect(),
        ),
        FilterValue::Text(text) => Value::Object(
            [("stringValue".to_string(), Value::String(text.clone()))]
                .into_iter()
                .collect(),
        ),
    }
}

pub(crate) fn event_payload(turns: &[Turn]) -> Vec<Value> {
    turns
        .iter()
        .map(|event| {
            object([(
                CONVERSATIONAL,
                object([
                    (CONTENT, object([(TEXT, Value::String(event.text.clone()))])),
                    (ROLE, Value::String(event.role.as_str().to_string())),
                ]),
            )])
        })
        .collect()
}

pub(crate) fn event_id(response: &Value) -> Result<stash_backend::EventId> {
    response
        .get(EVENT)
        .unwrap_or(response)
        .get(EVENT_ID)
        .and_then(Value::as_str)
        .map(stash_backend::EventId::from)
        .ok_or_else(|| BackendError::malformed(format!("append response has no {EVENT_ID}")))
}

// --- Reading responses ---

/// The record that a `BatchCreateMemoryRecords` or a
/// `BatchUpdateMemoryRecords` of one record gave.
pub(crate) fn created(response: &Value) -> Result<stash_backend::BackendId> {
    let failed = response
        .get(FAILED_RECORDS)
        .and_then(Value::as_array)
        .and_then(|failed| failed.first())
        .map(|failed| {
            let code = failed.get(ERROR_CODE).and_then(Value::as_i64);
            (
                code.and_then(|code| i32::try_from(code).ok()),
                failed.get(ERROR_MESSAGE).and_then(Value::as_str),
            )
        });
    let made: Vec<&str> = response
        .get(SUCCESSFUL_RECORDS)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|record| record.get(RECORD_ID).and_then(Value::as_str))
        .collect();
    crate::ops::created(failed, &made)
}

pub(crate) fn record(value: &Value) -> Result<MemoryRecord> {
    let id = value
        .get(RECORD_ID)
        .and_then(Value::as_str)
        .ok_or_else(|| BackendError::malformed(format!("record has no {RECORD_ID}")))?;

    let metadata = value.get(METADATA).map(metadata_bag).unwrap_or_default();
    Ok(MemoryRecord {
        id: id.to_string(),
        namespace: namespace(value.get(NAMESPACES))?,
        text: text(id, value.get(CONTENT))?,
        strategy_type: StrategyType::of(&metadata),
        record_type: RecordType::of(&metadata),
        metadata,
        created_at: value.get(CREATED_AT).and_then(timestamp).map(Timestamp),
    })
}

fn text(id: &str, content: Option<&Value>) -> Result<String> {
    let content = content
        .filter(|c| !c.is_null())
        .ok_or_else(|| BackendError::malformed(format!("memory record {id} has no content")))?;
    let text = match content {
        Value::String(text) => Some(text.as_str()),
        _ => content.get(TEXT).and_then(Value::as_str),
    };
    text.map(str::to_string)
        .ok_or_else(|| BackendError::malformed("memory record content is not text"))
}

/// The namespace field in either shape; which of the listed ones is kept is
/// [`one_namespace`]'s call.
fn namespace(value: Option<&Value>) -> Result<BackendDirPath> {
    match value {
        Some(Value::Array(items)) => one_namespace(items.iter().filter_map(Value::as_str)),
        // A Gateway may serialize a single-element list unwrapped.
        Some(Value::String(ns)) => one_namespace([ns.as_str()]),
        _ => Ok(BackendDirPath::root()),
    }
}

fn metadata_bag(value: &Value) -> MetadataBag {
    let Some(entries) = value.as_object() else {
        return MetadataBag::new();
    };
    entries
        .iter()
        .map(|(key, value)| (key.clone(), metadata_value(value)))
        .collect()
}

fn metadata_value(value: &Value) -> MetadataValue {
    if let Some(object) = value.as_object() {
        if let Some(at) = object.get("dateTimeValue").and_then(timestamp) {
            return MetadataValue::DateTime(at);
        }
        if let Some(n) = object.get("numberValue").and_then(Value::as_f64) {
            return MetadataValue::Number(n);
        }
        if let Some(s) = object.get("stringValue").and_then(Value::as_str) {
            return MetadataValue::Text(s.to_string());
        }
        if let Some(list) = object.get("stringListValue").and_then(Value::as_array) {
            return MetadataValue::TextList(
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            );
        }
        return MetadataValue::Unknown;
    }

    match value {
        Value::String(s) => MetadataValue::Text(s.clone()),
        Value::Number(n) => n
            .as_f64()
            .map(MetadataValue::Number)
            .unwrap_or(MetadataValue::Unknown),
        Value::Array(items) => MetadataValue::TextList(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        ),
        _ => MetadataValue::Unknown,
    }
}

pub(crate) fn timestamp(value: &Value) -> Option<SystemTime> {
    match value {
        Value::Number(n) => n.as_f64().map(from_epoch_secs),
        Value::String(s) => OffsetDateTime::parse(s, &Rfc3339)
            .ok()
            .map(SystemTime::from),
        _ => None,
    }
}

pub(crate) fn summaries<'a>(response: &'a Value, at: &str) -> Result<&'a Vec<Value>> {
    response
        .get(RECORD_SUMMARIES)
        .and_then(Value::as_array)
        .ok_or_else(|| BackendError::malformed(format!("{at} response has no {RECORD_SUMMARIES}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stash_backend::{PathSegment, Role, Turn};

    #[test]
    fn the_event_of_a_tool_turn_does_not_carry_its_directory() {
        let turn = Turn::new(Role::Tool, "{}", std::time::UNIX_EPOCH, "t")
            .with_cwd(Some("/Users/alice/proj".into()));

        let payload = serde_json::to_string(&event_payload(&[turn])).unwrap();

        assert!(!payload.contains("/Users/alice/proj"), "{payload}");
    }

    #[test]
    fn a_scope_names_the_field_the_service_filters_on() {
        // Which of the two field names is sent is the whole difference between
        // "this namespace" and "this namespace and below".
        let path = BackendDirPath::from_names(
            ["actor", "alice"]
                .iter()
                .map(|p| PathSegment::new(*p).expect("valid component")),
        );
        assert_eq!(
            scoped(&NamespaceScope::Exact(path.clone())),
            (NAMESPACE.to_string(), json!("/actor/alice"))
        );
        assert_eq!(
            scoped(&NamespaceScope::Subtree(path)),
            (NAMESPACE_PATH.to_string(), json!("/actor/alice"))
        );
        assert_eq!(
            scoped(&NamespaceScope::All),
            (NAMESPACE_PATH.to_string(), json!("/"))
        );
    }

    #[test]
    fn a_turn_becomes_a_conversational_payload_entry() {
        let payload = event_payload(&[Turn::new(
            Role::Assistant,
            "hello",
            from_epoch_secs(1.0),
            "t1",
        )]);
        assert_eq!(
            payload,
            vec![json!({"conversational": {"content": {"text": "hello"}, "role": "ASSISTANT"}})]
        );
    }

    #[test]
    fn an_event_id_is_read_wrapped_or_bare() {
        // The service wraps it; a Gateway may unwrap a single-field response.
        assert_eq!(
            &*event_id(&json!({"event": {"eventId": "event-1"}})).unwrap(),
            "event-1"
        );
        assert_eq!(
            &*event_id(&json!({"eventId": "event-1"})).unwrap(),
            "event-1"
        );

        let err = event_id(&json!({"event": {}})).unwrap_err();
        assert!(err.code.as_deref().unwrap().contains("eventId"), "{err}");
    }

    #[test]
    fn a_failed_record_gets_the_kind_of_its_error_code() {
        use stash_backend::BackendErrorKind;
        let failed = |record: Value| {
            created(&json!({ "successfulRecords": [], "failedRecords": [record] })).unwrap_err()
        };
        for (code, kind) in [
            (400, BackendErrorKind::Validation),
            (422, BackendErrorKind::Validation),
            (403, BackendErrorKind::AccessDenied),
            (404, BackendErrorKind::NotFound),
            (429, BackendErrorKind::Throttled),
            (500, BackendErrorKind::Unavailable),
        ] {
            let error = failed(json!({ "errorCode": code, "errorMessage": "no" }));
            assert_eq!(error.kind, kind, "{code}");
            assert_eq!(
                error.code.as_deref(),
                Some(format!("HTTP {code}: no").as_str())
            );
        }
        let no_code = failed(json!({ "errorMessage": "it failed" }));
        assert_eq!(no_code.kind, BackendErrorKind::Other);
        assert_eq!(no_code.code.as_deref(), Some("it failed"));
    }

    #[test]
    fn a_create_that_makes_no_record_or_two_is_malformed() {
        for response in [
            json!({ "successfulRecords": [], "failedRecords": [] }),
            json!({}),
            json!({ "successfulRecords": [{ "memoryRecordId": "a" }, { "memoryRecordId": "b" }] }),
        ] {
            let error = created(&response).unwrap_err();
            assert_eq!(
                error.kind,
                stash_backend::BackendErrorKind::Malformed,
                "{response}"
            );
        }
        let made = json!({ "successfulRecords": [{ "memoryRecordId": "record-1" }] });
        assert_eq!(&*created(&made).unwrap(), "record-1");
    }

    #[test]
    fn a_full_record_crosses_intact() {
        let record = record(&json!({
            "memoryRecordId": "record-1",
            "content": {"text": "a remembered fact"},
            "namespaces": ["/actor/alice"],
            "createdAt": 1_700_000_000,
            "metadata": {"note": {"stringValue": "hello"}},
        }))
        .unwrap();

        assert_eq!(record.id, "record-1");
        assert_eq!(record.text, "a remembered fact");
        assert_eq!(record.namespace.to_string(), "actor/alice");
        assert_eq!(
            record.created_at,
            Some(Timestamp(from_epoch_secs(1_700_000_000.0)))
        );
        assert_eq!(record.metadata["note"], MetadataValue::Text("hello".into()));
    }

    #[test]
    fn a_record_without_an_id_is_malformed() {
        // Its id is what `fetch` is later called with; a synthesized one would
        // name nothing.
        let err = record(&json!({"content": {"text": "body"}})).unwrap_err();
        assert!(
            err.code.as_deref().unwrap().contains("memoryRecordId"),
            "{err}"
        );
    }

    #[test]
    fn a_record_without_content_is_malformed() {
        for value in [
            json!({"memoryRecordId": "record-1"}),
            json!({"memoryRecordId": "record-1", "content": null}),
        ] {
            assert_eq!(
                record(&value).unwrap_err().code.as_deref(),
                Some("memory record record-1 has no content"),
                "{value}"
            );
        }
    }

    /// `value` as a record. A value with no `content` gets one.
    fn record_of(mut value: Value) -> MemoryRecord {
        if let Some(fields) = value.as_object_mut() {
            fields
                .entry(CONTENT.to_string())
                .or_insert(json!({"text": "body"}));
        }
        record(&value).expect("valid record")
    }

    #[test]
    fn content_that_is_not_text_is_surfaced_not_swallowed() {
        // Reporting it as an absent body would leave `fetch` refetching forever.
        let err = record(&json!({
            "memoryRecordId": "record-1",
            "content": {"blob": "AAAA"},
        }))
        .unwrap_err();
        assert_eq!(
            err.code.as_deref(),
            Some("memory record content is not text")
        );
    }

    #[test]
    fn a_flattened_single_variant_union_is_still_read() {
        // A Gateway may serialize `content` as a bare string rather than the
        // modeled `{"text": …}`.
        let record = record_of(json!({"memoryRecordId": "r", "content": "body"}));
        assert_eq!(record.text, "body");
    }

    #[test]
    fn a_lone_namespace_is_accepted_unwrapped() {
        assert_eq!(
            record_of(json!({"memoryRecordId": "r", "namespaces": "/team"}))
                .namespace
                .to_string(),
            "team"
        );
        assert_eq!(
            record_of(json!({"memoryRecordId": "r"})).namespace,
            BackendDirPath::root(),
            "no namespace is a root-level record, not an error"
        );
    }

    #[test]
    fn a_record_in_several_namespaces_is_filed_under_one() {
        // Filing it under both would show the same record twice under one mount.
        let record = record_of(json!({
            "memoryRecordId": "r",
            "namespaces": ["/team", "/actor/alice"],
        }));
        assert_eq!(record.namespace.to_string(), "team");
    }

    #[test]
    fn the_strategy_and_record_types_are_read_from_the_record_metadata() {
        let record = record_of(json!({
            "memoryRecordId": "r",
            "metadata": {
                "x-amz-agentcore-memory-strategyType": {"stringValue": "EPISODIC"},
                "x-amz-agentcore-memory-recordType": {"stringValue": "REFLECTION"},
            },
        }));
        assert_eq!(record.strategy_type, Some(StrategyType::Episodic));
        assert_eq!(record.record_type, Some(RecordType::Reflection));
        let bare = record_of(json!({"memoryRecordId": "r"}));
        assert_eq!((bare.strategy_type, bare.record_type), (None, None));
    }

    #[test]
    fn every_metadata_variant_is_read_in_either_spelling() {
        let tagged = metadata_bag(&json!({
            "when": {"dateTimeValue": 1_700_000_000},
            "score": {"numberValue": 2.5},
            "note": {"stringValue": "hello"},
            "labels": {"stringListValue": ["a", "b"]},
        }));
        assert_eq!(
            tagged["when"],
            MetadataValue::DateTime(from_epoch_secs(1_700_000_000.0))
        );
        assert_eq!(tagged["score"], MetadataValue::Number(2.5));
        assert_eq!(tagged["note"], MetadataValue::Text("hello".into()));
        assert_eq!(
            tagged["labels"],
            MetadataValue::TextList(vec!["a".into(), "b".into()])
        );

        // Flattened: the rendered file must not depend on which the Gateway chose.
        let flat = metadata_bag(&json!({
            "score": 2.5,
            "note": "hello",
            "labels": ["a", "b"],
        }));
        assert_eq!(flat["score"], tagged["score"]);
        assert_eq!(flat["note"], tagged["note"]);
        assert_eq!(flat["labels"], tagged["labels"]);
    }

    #[test]
    fn an_unrecognized_metadata_shape_keeps_its_key() {
        // So a value shape this build predates does not look like a key the
        // service never sent.
        let bag = metadata_bag(&json!({
            "odd": {"someFutureValue": {"nested": true}},
            "alsoOdd": true,
        }));
        assert_eq!(bag["odd"], MetadataValue::Unknown);
        assert_eq!(bag["alsoOdd"], MetadataValue::Unknown);
    }

    #[test]
    fn a_non_object_metadata_field_is_no_metadata() {
        assert!(metadata_bag(&json!("nonsense")).is_empty());
        assert!(metadata_bag(&json!(null)).is_empty());
    }

    #[test]
    fn a_timestamp_is_read_in_either_spelling() {
        let expected = from_epoch_secs(1_700_000_000.0);
        assert_eq!(timestamp(&json!(1_700_000_000)), Some(expected));
        assert_eq!(timestamp(&json!(1_700_000_000.0)), Some(expected));
        assert_eq!(timestamp(&json!("2023-11-14T22:13:20Z")), Some(expected));
        // A modeled field carries a full instant, so an offset is unambiguous.
        assert_eq!(
            timestamp(&json!("2023-11-14T17:13:20-05:00")),
            Some(expected)
        );
        assert_eq!(timestamp(&json!("whenever")), None);
        assert_eq!(timestamp(&json!(null)), None);
    }

    #[test]
    fn a_response_without_summaries_names_the_field_it_wanted() {
        let err = summaries(&json!({"unexpected": []}), "list").unwrap_err();
        let code = err.code.as_deref().unwrap();
        assert!(code.contains("memoryRecordSummaries"), "{code}");
        assert!(code.contains("list"), "{code}");

        // An empty array is a valid empty page, not a missing field.
        assert_eq!(
            summaries(&json!({"memoryRecordSummaries": []}), "list")
                .unwrap()
                .len(),
            0
        );
    }
}
