use std::time::SystemTime;

use async_trait::async_trait;
use stash_backend::{
    BackendDirPath, BackendError, BackendId, EventId, ListRequest, NamespaceScope, NoteCopy, Page,
    Result, Scored, SearchRequest, TrajectoryBatch,
};

use crate::model::MemoryRecord;

pub mod http;
pub mod sdk;

/// The names of the six Memory APIs, as the label `stash.source.operation`
/// of a request. The two transports send the same six.
pub(crate) const LIST_MEMORY_RECORDS: &str = "ListMemoryRecords";
pub(crate) const GET_MEMORY_RECORD: &str = "GetMemoryRecord";
pub(crate) const RETRIEVE_MEMORY_RECORDS: &str = "RetrieveMemoryRecords";
pub(crate) const CREATE_EVENT: &str = "CreateEvent";
pub(crate) const BATCH_CREATE_MEMORY_RECORDS: &str = "BatchCreateMemoryRecords";
pub(crate) const BATCH_UPDATE_MEMORY_RECORDS: &str = "BatchUpdateMemoryRecords";
pub(crate) mod wire;

#[cfg(test)]
pub(crate) mod testing;

#[async_trait]
pub trait MemoryOps: Send + Sync + 'static {
    /// `ListMemoryRecords`: one page of `req.scope`, resuming at `req.cursor`.
    async fn list_records(&self, req: &ListRequest) -> Result<Page<MemoryRecord>>;

    /// `GetMemoryRecord`.
    async fn get_record(&self, id: &str) -> Result<MemoryRecord>;

    /// `RetrieveMemoryRecords`: up to `request.limit` records ranked against the query.
    async fn retrieve_records(&self, request: &SearchRequest) -> Result<Vec<Scored<MemoryRecord>>>;

    /// `CreateEvent`: `batch` written under `actor`, stamped `at`, with
    /// `client_token` so that the service stores a retry once.
    async fn append_event(
        &self,
        actor: &str,
        client_token: &str,
        at: SystemTime,
        batch: &TrajectoryBatch,
    ) -> Result<EventId>;

    /// `BatchCreateMemoryRecords`: `note` as one record in `namespace`, with
    /// no strategy, and with `token` as the client token and the request
    /// identifier, so that the service stores a retry once.
    async fn create_record(
        &self,
        namespace: &str,
        token: &str,
        note: &NoteCopy,
    ) -> Result<BackendId>;

    /// `BatchUpdateMemoryRecords`: the record `id` gets the fields of `note`,
    /// as `create_record` sends them. The API takes no client token, so a
    /// retry sets the same text again. A record that is gone is `NotFound`.
    async fn update_record(&self, id: &str, namespace: &str, note: &NoteCopy) -> Result<BackendId>;
}

/// The record that a create or an update of one record gave, from either
/// transport: `failed` is the `errorCode` and the `errorMessage` of the failed
/// record, and `made` holds the ID of each record that succeeded.
pub(crate) fn created(
    failed: Option<(Option<i32>, Option<&str>)>,
    made: &[&str],
) -> Result<BackendId> {
    match (failed, made) {
        (Some((Some(code), message)), _) => Err(BackendError::from_status(
            u16::try_from(code).unwrap_or(0),
            message.unwrap_or_default(),
        )),
        (Some((None, message)), _) => Err(BackendError::other()
            .with_code(message.unwrap_or("the record failed with no errorCode"))),
        (None, [id]) => Ok(BackendId::from(*id)),
        (None, made) => Err(BackendError::malformed(format!(
            "the call for 1 record gave {} records",
            made.len()
        ))),
    }
}

/// One metadata predicate the Memory service evaluates server-side, on both the
/// list and the retrieve verb. Re-exported from the backend-neutral definition;
/// the memory backend translates these into the SDK's filter expression.
pub use stash_backend::{FilterOp, FilterValue, MetadataFilter};

/// The service-generated metadata key holding a record's creation time. Filtered
/// on by both `ListMemoryRecords` and `RetrieveMemoryRecords`.
pub const CREATED_AT_KEY: &str = "x-amz-agentcore-memory-createdAt";

/// A `createdAt <op> <unix seconds>` predicate — the one hydration builds today.
/// Kept as a constructor so the system key spelling lives in one place.
pub fn created_at_filter(op: FilterOp, unix_secs: i64) -> MetadataFilter {
    MetadataFilter {
        key: CREATED_AT_KEY.to_string(),
        op,
        value: FilterValue::DateTime(unix_secs),
    }
}

pub(crate) const ROOT_NAMESPACE: &str = "/";

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum NamespaceFilter {
    /// Records in exactly this namespace and no deeper.
    Exact(String),
    /// Records anywhere at or below this namespace.
    Path(String),
}

impl NamespaceFilter {
    pub fn of(scope: &NamespaceScope) -> Self {
        match scope {
            NamespaceScope::Exact(path) => NamespaceFilter::Exact(absolute_namespace(path)),
            NamespaceScope::Subtree(path) => NamespaceFilter::Path(absolute_namespace(path)),
            NamespaceScope::All => NamespaceFilter::Path(ROOT_NAMESPACE.to_string()),
        }
    }
}

fn absolute_namespace(path: &BackendDirPath) -> String {
    if path.is_root() {
        ROOT_NAMESPACE.to_string()
    } else {
        format!("/{path}")
    }
}

/// The first namespace of a record, as a folder below the source root: its
/// parts without the slashes around them, so `/actor/alice/` is `actor/alice`.
/// A part that cannot be a folder, such as `..`, is malformed, because a
/// record must not move to another folder.
pub(crate) fn one_namespace<'a>(
    listed: impl IntoIterator<Item = &'a str>,
) -> Result<BackendDirPath> {
    let namespace = listed.into_iter().next().unwrap_or_default();
    let parts = namespace
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    BackendDirPath::parse(&parts).map_err(|error| {
        BackendError::malformed(format!("namespace {namespace:?} is not a folder: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_backend::PathSegment;

    fn path(parts: &[&str]) -> BackendDirPath {
        BackendDirPath::from_names(
            parts
                .iter()
                .map(|p| PathSegment::new(*p).expect("valid component")),
        )
    }

    #[test]
    fn a_namespace_renders_absolute_for_the_service() {
        assert_eq!(
            NamespaceFilter::of(&NamespaceScope::Exact(path(&["actor", "alice"]))),
            NamespaceFilter::Exact("/actor/alice".to_string())
        );
        // No trailing separator: the service's `namespace` is a prefix filter, so
        // `/actor/alice/` would skip the records whose namespace *is*
        // `/actor/alice`.
        assert_eq!(
            NamespaceFilter::of(&NamespaceScope::Subtree(path(&["actor", "alice"]))),
            NamespaceFilter::Path("/actor/alice".to_string())
        );
    }

    #[test]
    fn the_exact_and_recursive_filters_stay_distinct() {
        // The whole reason `NamespaceScope` has two non-`All` variants: they map
        // to two different service parameters, and swapping them silently widens
        // or narrows what a mount exposes.
        let scope = path(&["team"]);
        assert!(matches!(
            NamespaceFilter::of(&NamespaceScope::Exact(scope.clone())),
            NamespaceFilter::Exact(_)
        ));
        assert!(matches!(
            NamespaceFilter::of(&NamespaceScope::Subtree(scope)),
            NamespaceFilter::Path(_)
        ));
    }

    #[test]
    fn a_namespace_read_back_becomes_a_folder_below_the_source_root() {
        assert_eq!(
            one_namespace(["/actor/alice/facts"]).unwrap(),
            path(&["actor", "alice", "facts"])
        );
        assert_eq!(
            one_namespace(["actor/alice"]).unwrap(),
            path(&["actor", "alice"])
        );
        for decorated in ["/actor/alice/", "//actor//alice//"] {
            assert_eq!(
                one_namespace([decorated]).unwrap(),
                path(&["actor", "alice"]),
                "{decorated}"
            );
        }
    }

    #[test]
    fn an_absent_or_empty_namespace_is_the_source_root() {
        // The empty folder, not an error: a namespaceless record is a top-level
        // object.
        for ns in ["", "/", "///"] {
            assert_eq!(
                one_namespace([ns]).unwrap(),
                BackendDirPath::root(),
                "{ns:?}"
            );
        }
    }

    #[test]
    fn a_namespace_that_cannot_be_a_folder_is_malformed_and_named() {
        // Dropped, the `..` would move the record to the parent folder unseen.
        for ns in ["/actor/..", "/actor/a\0b"] {
            let error = one_namespace([ns]).unwrap_err();
            assert_eq!(error.kind, stash_backend::BackendErrorKind::Malformed);
            assert!(
                error
                    .code
                    .as_deref()
                    .unwrap()
                    .starts_with(&format!("namespace {ns:?} is not a folder")),
                "{error}"
            );
        }
    }

    #[test]
    fn a_record_is_filed_under_one_namespace_of_however_many() {
        assert_eq!(
            one_namespace(["/team", "/actor/alice"]).unwrap(),
            path(&["team"])
        );
        assert_eq!(one_namespace([]).unwrap(), BackendDirPath::root());
    }

    #[test]
    fn the_whole_memory_is_the_root_of_the_hierarchy() {
        // Not "no filter": the service requires one of the two on every request.
        assert_eq!(
            NamespaceFilter::of(&NamespaceScope::All),
            NamespaceFilter::Path("/".to_string())
        );
        assert_eq!(
            NamespaceFilter::of(&NamespaceScope::Subtree(BackendDirPath::root())),
            NamespaceFilter::Path("/".to_string())
        );
    }
}
