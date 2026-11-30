use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use stash_backend::{
    BackendError, BackendId, Cursor, EventId, ListRequest, MetadataValue, NOTE_KEY, NamespaceScope,
    NoteCopy, Page, Result, Scored, SearchRequest, Timestamp, TrajectoryBatch,
};

use crate::model::MemoryRecord;
use crate::ops::{MemoryOps, one_namespace};

/// A note of the store `3f9c0d`, saved at 1,794,700,800 seconds after the
/// epoch.
pub(crate) fn build_steps() -> NoteCopy {
    NoteCopy {
        store: "3f9c0d".into(),
        name: "build-steps".into(),
        text: "# Build steps\n\n## Key facts\n- Run `make lint`.\n".into(),
        saved_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_794_700_800),
    }
}

/// One `append_event` call, as the transport saw it.
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct AppendedEvent {
    pub(crate) actor_id: String,
    pub(crate) session_id: String,
    pub(crate) at: SystemTime,
    pub(crate) client_token: String,
    pub(crate) turns: usize,
}

pub(crate) struct FakeOps {
    listing: Page<MemoryRecord>,
    records: BTreeMap<String, MemoryRecord>,
    /// The answer to each scope that `retrieve_records` can be asked for.
    hits: Vec<(NamespaceScope, Result<Vec<Scored<MemoryRecord>>>)>,
    /// The scope of each `retrieve_records` call, in order.
    searched: Arc<Mutex<Vec<NamespaceScope>>>,
    appended: Arc<Mutex<Vec<AppendedEvent>>>,
    /// Calls left to fail as throttled, across every operation.
    failures: AtomicU32,
    /// Each record that `create_record` made and `update_record` changed,
    /// which `list_records` lists after the listing, and the token of its
    /// create.
    created: Arc<Mutex<Vec<(MemoryRecord, String)>>>,
    /// Every call made, failed ones included.
    calls: Arc<AtomicU32>,
    /// The cursor each `list_records` call asked for, in order.
    cursors: Arc<Mutex<Vec<Option<Cursor>>>>,
}

impl FakeOps {
    pub(crate) fn new() -> Self {
        FakeOps {
            listing: Page::default(),
            records: BTreeMap::new(),
            hits: Vec::new(),
            searched: Arc::new(Mutex::new(Vec::new())),
            appended: Arc::new(Mutex::new(Vec::new())),
            created: Arc::new(Mutex::new(Vec::new())),
            failures: AtomicU32::new(0),
            calls: Arc::new(AtomicU32::new(0)),
            cursors: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Fail the next `n` calls, whichever operation they are, as throttled.
    pub(crate) fn failing(self, n: u32) -> Self {
        self.failures.store(n, Ordering::SeqCst);
        self
    }

    /// A handle on the call count, readable after the ops are moved.
    pub(crate) fn calls(&self) -> Arc<AtomicU32> {
        self.calls.clone()
    }

    /// A handle on the cursors `list_records` was called with.
    pub(crate) fn cursors(&self) -> Arc<Mutex<Vec<Option<Cursor>>>> {
        self.cursors.clone()
    }

    /// Count this call, and fail it if failures remain.
    fn attempt(&self) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let failed = self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if failed {
            Err(BackendError::throttled())
        } else {
            Ok(())
        }
    }

    pub(crate) fn listing(mut self, page: Page<MemoryRecord>) -> Self {
        self.listing = page;
        self
    }

    pub(crate) fn with_record(mut self, record: MemoryRecord) -> Self {
        self.records.insert(record.id.clone(), record);
        self
    }

    /// The hits of a search of `scope`. A scope with no hits finds nothing.
    pub(crate) fn hits(mut self, scope: NamespaceScope, hits: Vec<Scored<MemoryRecord>>) -> Self {
        self.hits.push((scope, Ok(hits)));
        self
    }

    /// A search of `scope` fails as unavailable.
    pub(crate) fn failing_in(mut self, scope: NamespaceScope) -> Self {
        self.hits.push((scope, Err(BackendError::unavailable())));
        self
    }

    /// A handle on the scopes that `retrieve_records` was called with.
    pub(crate) fn searched(&self) -> Arc<Mutex<Vec<NamespaceScope>>> {
        self.searched.clone()
    }

    /// A handle on what has been appended, readable after the ops are moved into
    /// the backend.
    pub(crate) fn appended(&self) -> Arc<Mutex<Vec<AppendedEvent>>> {
        self.appended.clone()
    }

    /// A handle on each record that `create_record` made, with its token.
    pub(crate) fn created(&self) -> Arc<Mutex<Vec<(MemoryRecord, String)>>> {
        self.created.clone()
    }
}

#[async_trait]
impl MemoryOps for FakeOps {
    async fn list_records(&self, req: &ListRequest) -> Result<Page<MemoryRecord>> {
        self.cursors
            .lock()
            .expect("cursor log poisoned")
            .push(req.cursor.clone());
        self.attempt()?;
        let mut page = self.listing.clone();
        let created = self.created.lock().expect("created log poisoned");
        page.items
            .extend(created.iter().map(|(record, _)| record.clone()));
        Ok(page)
    }

    async fn get_record(&self, id: &str) -> Result<MemoryRecord> {
        self.attempt()?;
        self.records
            .get(id)
            .cloned()
            .ok_or_else(BackendError::not_found)
    }

    async fn retrieve_records(&self, request: &SearchRequest) -> Result<Vec<Scored<MemoryRecord>>> {
        self.searched
            .lock()
            .expect("scope log poisoned")
            .push(request.scope.clone());
        self.attempt()?;
        self.hits
            .iter()
            .find(|(scope, _)| *scope == request.scope)
            .map_or_else(|| Ok(Vec::new()), |(_, answer)| answer.clone())
    }

    async fn append_event(
        &self,
        actor: &str,
        client_token: &str,
        at: SystemTime,
        batch: &TrajectoryBatch,
    ) -> Result<EventId> {
        self.attempt()?;
        self.appended
            .lock()
            .expect("appended log poisoned")
            .push(AppendedEvent {
                actor_id: actor.to_string(),
                session_id: batch.session.as_str().to_string(),
                at,
                client_token: client_token.to_string(),
                turns: batch.turns.len(),
            });
        Ok(EventId::from("event-1"))
    }

    async fn create_record(
        &self,
        namespace: &str,
        token: &str,
        note: &NoteCopy,
    ) -> Result<BackendId> {
        self.attempt()?;
        let mut created = self.created.lock().expect("created log poisoned");
        let id = format!("record-{}", created.len() + 1);
        let record = note_record(id, namespace, note)?;
        let id = BackendId::from(record.id.as_str());
        created.push((record, token.to_string()));
        Ok(id)
    }

    async fn update_record(&self, id: &str, namespace: &str, note: &NoteCopy) -> Result<BackendId> {
        self.attempt()?;
        let mut created = self.created.lock().expect("created log poisoned");
        let (held, _) = created
            .iter_mut()
            .find(|(record, _)| record.id == id)
            .ok_or_else(BackendError::not_found)?;
        *held = note_record(id.to_string(), namespace, note)?;
        Ok(BackendId::from(id))
    }
}

/// The record `id` of `note` in `namespace`, as the service keeps it.
fn note_record(id: String, namespace: &str, note: &NoteCopy) -> Result<MemoryRecord> {
    Ok(MemoryRecord {
        namespace: one_namespace([namespace])?,
        text: note.text.clone(),
        metadata: [(NOTE_KEY.to_string(), MetadataValue::Text(note.key()))].into(),
        created_at: Some(Timestamp(note.saved_at)),
        ..MemoryRecord::new(id)
    })
}
