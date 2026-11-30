//! The consumer that writes a mount's records back to one of its sources: it
//! cuts each group into the calls that the source accepts, and sends them.
//! It sends only the kinds that the source writes back, and passes over the
//! rest.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use stash_backend::{
    AnySource, BackendError, BackendErrorKind, BackendId, Grouping, NoteCopy, SessionId,
    TrajectoryBatch, Turn, WriteBack, WriteItem,
};

use crate::consumer::{Consumer, ConsumerInput, run_blocking};
use crate::options::SyncOptions;
use crate::queue::{ConsumerId, Queue, Record, read_json};

pub struct WriterInput {
    pub name: String,
    // String is why the source did not start
    pub source: Result<Arc<dyn AnySource>, String>,
}

impl WriterInput {
    /// The writer as a consumer of `queue`, with the send limit of `options`.
    pub fn into_consumer(self, queue: &Queue, options: &SyncOptions) -> ConsumerInput {
        let id = ConsumerId::Writer(self.name);
        match self.source {
            Ok(source) => ConsumerInput::Started(Arc::new(SourceWriter::new(
                id,
                queue,
                source,
                options.send_time_limit,
            ))),
            Err(reason) => ConsumerInput::Down { id, reason },
        }
    }
}

/// A source of the mount that writes back, as a consumer of the queue.
pub(crate) struct SourceWriter {
    id: ConsumerId,
    queue: Queue,
    source: Arc<dyn AnySource>,
    /// Each call to the source ends with a timeout after this.
    send_time_limit: Duration,
}

/// The record of one note in the source, in `writers/<w>/records.json`, by
/// the name of the note ([`NoteCopy::name`]).
#[derive(Serialize, Deserialize)]
struct SentNote {
    record: String,
    saved_at: SystemTime,
}

impl SourceWriter {
    pub(crate) fn new(
        id: ConsumerId,
        queue: &Queue,
        source: Arc<dyn AnySource>,
        send_time_limit: Duration,
    ) -> Self {
        SourceWriter {
            id,
            queue: queue.clone(),
            source,
            send_time_limit,
        }
    }

    async fn send(&self, item: WriteItem<'_>) -> Result<BackendId, BackendError> {
        tokio::time::timeout(self.send_time_limit, self.source.ingest(item))
            .await
            .unwrap_or_else(|_| Err(BackendError::timeout()))
    }

    /// Update the record of `note` that an earlier send made, or create one.
    /// The records file keeps the record outside the stream, because the trim
    /// removes the folder of an idle stream. A text older than the one that
    /// the source has, such as a redrive of a refused text, is not sent. A note
    /// goes through the queue and the writer of the turns, because a queue of
    /// its own would repeat this writer.
    async fn send_note(&self, note: &NoteCopy) -> Result<(), BackendError> {
        let file = self.queue.records_file(&self.id.label());
        let read = file.clone();
        let mut records: BTreeMap<String, SentNote> =
            run_blocking(move || Ok(read_json(&read)?.unwrap_or_default()))
                .await
                .map_err(records_error)?;
        let sent = records.get(&note.name);
        if sent.is_some_and(|sent| sent.saved_at > note.saved_at) {
            return Ok(());
        }
        let record = sent.map(|sent| BackendId::from(sent.record.as_str()));
        let updated = self.send(WriteItem::Note {
            note,
            record: record.as_ref(),
        });
        let id = match updated.await {
            Err(error) if record.is_some() && error.kind == BackendErrorKind::NotFound => {
                self.send(WriteItem::Note { note, record: None }).await?
            }
            sent => sent?,
        };
        let sent = SentNote {
            record: id.to_string(),
            saved_at: note.saved_at,
        };
        records.insert(note.name.clone(), sent);
        let bytes = serde_json::to_vec_pretty(&records).map_err(records_error)?;
        let queue = self.queue.clone();
        run_blocking(move || queue.write(&file, &bytes))
            .await
            .map_err(records_error)
    }
}

/// A records file that cannot be read or written: the writer sends the note
/// again later.
fn records_error(error: impl std::fmt::Display) -> BackendError {
    BackendError::other().with_code(format!("the records file of the writer: {error}"))
}

#[async_trait]
impl Consumer for SourceWriter {
    fn id(&self) -> &ConsumerId {
        &self.id
    }

    fn grouping(&self) -> Grouping {
        self.source.grouping()
    }

    async fn handle(&self, records: &[Record]) -> Result<(), BackendError> {
        // A note is a group of its own.
        if let [Record::Note { note, .. }] = records {
            if !self.source.writes(WriteBack::Notes) {
                return Ok(());
            }
            return self.send_note(note).await;
        }
        if !self.source.writes(WriteBack::Trajectory) {
            return Ok(());
        }
        for batch in create_batches(records, &self.grouping()) {
            self.send(WriteItem::Trajectory(&batch)).await?;
        }
        Ok(())
    }
}

/// The calls that `records` make: one for each ingest record; for turn
/// records, their turns cut by the limits of `grouping`.
fn create_batches(records: &[Record], grouping: &Grouping) -> Vec<TrajectoryBatch> {
    let Some(head) = records.first() else {
        return Vec::new();
    };
    match head {
        Record::Ingest { .. } => records.iter().filter_map(Record::batch).cloned().collect(),
        Record::Note { .. } => Vec::new(),
        Record::Turns { batch, .. } => {
            let turns = records
                .iter()
                .filter_map(Record::batch)
                .flat_map(|batch| batch.turns.iter().cloned())
                .collect();
            batches_within(
                turns,
                &batch.session,
                grouping.max_turns,
                grouping.max_bytes,
            )
        }
    }
}

pub(crate) const MAX_ITEMS: usize = 100;
pub(crate) const MAX_MSG_BYTES: usize = 100_000;
pub(crate) const MAX_EVENT_BYTES: usize = 10 * 1024 * 1024;

/// [`batches_within`] with the service's limit for one call,
/// [`MAX_EVENT_BYTES`].
pub(crate) fn batches(
    turns: Vec<Turn>,
    stream_id: &SessionId,
    batch_size: usize,
) -> Vec<TrajectoryBatch> {
    batches_within(turns, stream_id, batch_size, MAX_EVENT_BYTES)
}

/// Cut the turns of one session into calls. A turn longer than
/// [`MAX_MSG_BYTES`] is split first. A call closes before the turn that would
/// pass `batch_size` turns or `max_event_bytes` bytes; the rest closes at the
/// end.
pub(crate) fn batches_within(
    turns: Vec<Turn>,
    stream_id: &SessionId,
    batch_size: usize,
    max_event_bytes: usize,
) -> Vec<TrajectoryBatch> {
    let cap = batch_size.clamp(1, MAX_ITEMS);
    let mut out = Vec::new();
    let mut open = TrajectoryBatch::new(stream_id.clone(), Vec::new());
    let mut open_bytes = 0usize;

    for turn in turns {
        for piece in split_oversize_turn(&turn, MAX_MSG_BYTES) {
            let bytes = piece.text.len();
            // Close the open batch *before* placing the turn that would overflow
            // it, so that turn opens the next one.
            if !open.turns.is_empty()
                && (open.turns.len() >= cap || open_bytes + bytes > max_event_bytes)
            {
                out.push(std::mem::replace(
                    &mut open,
                    TrajectoryBatch::new(stream_id.clone(), Vec::new()),
                ));
                open_bytes = 0;
            }
            open_bytes += bytes;
            open.turns.push(piece);
        }
    }

    if !open.turns.is_empty() {
        out.push(open);
    }
    out
}

/// Split a turn into pieces whose text each fits within `max_bytes`, never
/// cutting a UTF-8 codepoint. Piece ids are `<id>__part<n>`.
fn split_oversize_turn(turn: &Turn, max_bytes: usize) -> Vec<Turn> {
    if turn.text.len() <= max_bytes {
        return vec![turn.clone()];
    }

    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut idx = 0usize;

    for ch in turn.text.chars() {
        // A single char wider than the budget can't be placed; with a sane
        // `max_bytes` (100 KB) this never happens, but guard rather than loop.
        if current.len() + ch.len_utf8() > max_bytes && !current.is_empty() {
            pieces.push(piece(turn, &current, idx));
            idx += 1;
            current.clear();
        }
        current.push(ch);
    }
    if !current.is_empty() {
        pieces.push(piece(turn, &current, idx));
    }
    pieces
}

fn piece(turn: &Turn, text: &str, idx: usize) -> Turn {
    Turn::new(turn.role, text, turn.at, format!("{}__part{idx}", turn.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_backend::Role;

    fn stream(name: &str) -> SessionId {
        SessionId::try_from(name).unwrap()
    }

    fn turn(id: &str, text: &str) -> Turn {
        Turn::new(Role::User, text, std::time::UNIX_EPOCH, id)
    }

    fn ids(batches: &[TrajectoryBatch]) -> Vec<Vec<&str>> {
        batches
            .iter()
            .map(|b| b.turns.iter().map(|t| t.id.as_str()).collect())
            .collect()
    }

    #[test]
    fn no_turns_means_no_batches() {
        assert!(batches(Vec::new(), &stream("s"), 10).is_empty());
    }

    #[test]
    fn turns_within_the_limits_are_one_batch() {
        let got = batches(vec![turn("a", "1"), turn("b", "2")], &stream("s"), 10);
        assert_eq!(ids(&got), [["a", "b"]]);
        assert_eq!(got[0].session, stream("s"));
    }

    #[test]
    fn the_count_limit_closes_a_batch() {
        let turns = vec![turn("a", "1"), turn("b", "2"), turn("c", "3")];
        // The third turn does not join a full batch; it opens the next one.
        assert_eq!(
            ids(&batches(turns, &stream("s"), 2)),
            [vec!["a", "b"], vec!["c"]]
        );
    }

    #[test]
    fn a_batch_size_of_zero_behaves_as_one() {
        // Clamped rather than refused: a misconfigured size should still make
        // progress, one turn at a time.
        let turns = vec![turn("a", "1"), turn("b", "2")];
        assert_eq!(
            ids(&batches(turns, &stream("s"), 0)),
            [vec!["a"], vec!["b"]]
        );
    }

    #[test]
    fn the_byte_limit_closes_a_batch() {
        // Two 6-byte turns against a 10-byte ceiling: the second cannot join.
        let turns = vec![turn("a", "aaaaaa"), turn("b", "bbbbbb")];
        let got = batches_within(turns, &stream("s"), 100, 10);
        assert_eq!(ids(&got), [vec!["a"], vec!["b"]]);
    }

    #[test]
    fn a_turn_alone_over_the_byte_limit_still_ships() {
        // Nothing to split it against (it is under MAX_MSG_BYTES), and dropping
        // it would lose data — so it goes out in a batch of its own.
        let got = batches_within(vec![turn("a", "aaaaaa")], &stream("s"), 100, 3);
        assert_eq!(ids(&got), [vec!["a"]]);
    }

    #[test]
    fn split_leaves_small_turns_untouched() {
        let t = turn("id", "small");
        let pieces = split_oversize_turn(&t, MAX_MSG_BYTES);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].id, "id");
    }

    #[test]
    fn split_never_breaks_a_codepoint() {
        // Each "😀" is 4 UTF-8 bytes; a byte-offset split would shear one.
        let text = "😀".repeat(10);
        let t = turn("id", &text);
        let pieces = split_oversize_turn(&t, 7); // 7 bytes = one emoji + change
        // Every piece must be valid UTF-8 that re-concatenates to the original.
        let rejoined: String = pieces.iter().map(|p| p.text.clone()).collect();
        assert_eq!(rejoined, text);
        for (i, p) in pieces.iter().enumerate() {
            assert!(p.text.len() <= 7, "piece {i} exceeded max_bytes");
            assert_eq!(p.id, format!("id__part{i}"));
        }
    }

    #[test]
    fn a_piece_holds_at_most_the_100_000_characters_that_agentcore_memory_accepts() {
        let pieces = split_oversize_turn(&turn("big", &"x".repeat(100_001)), MAX_MSG_BYTES);
        let lengths: Vec<_> = pieces.iter().map(|p| p.text.chars().count()).collect();
        assert_eq!(lengths, [100_000, 1]);
    }

    #[test]
    fn an_oversize_turn_is_split_then_batched() {
        // 250 KB splits into three ≤100 KB pieces, which then fill batches like
        // any other turn — the split runs before the grouping, not after.
        let t = turn("big", &"x".repeat(250 * 1024));
        let got = batches(vec![t], &stream("s"), 2);
        assert_eq!(
            ids(&got),
            [vec!["big__part0", "big__part1"], vec!["big__part2"]]
        );
    }
}
