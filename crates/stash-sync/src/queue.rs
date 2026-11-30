//! The write-back queue of one mount: one ordered log of records for each
//! stream, and one cursor for each consumer in each log.
//!
//! The producers append records, each in its own module: the transcript of a
//! turn-end hook ([`crate::capture`]), a program's batch ([`crate::ingest`]),
//! and a saved note ([`crate::notes`]). Each consumer reads the logs from its own cursors
//! ([`crate::consumer`]): each writer ([`crate::writer`]), and the read tracker
//! of the daemon. A record goes when every consumer has passed it
//! ([`Queue::trim_sent_records`]).
//!
//! One task writes the logs: the queue actor ([`crate::QueueHandle`]).
//! It appends, reads transcripts, and trims, one step after another, so no two
//! of them meet in a log. A writer only reads the logs, and writes its own
//! cursors and its own `terminal/`.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stash_backend::{NoteCopy, SessionId, TrajectoryBatch, WriteBack};

use crate::consumer::MAX_GROUP_RECORDS;
use crate::folder::try_queued_files;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Turns {
        appended_at: f64,
        /// The byte of the transcript that the read reached.
        read_to: u64,
        batch: TrajectoryBatch,
    },
    Ingest {
        appended_at: f64,
        batch: TrajectoryBatch,
    },
    /// The newest text of one note of the local store.
    Note { appended_at: f64, note: NoteCopy },
}

impl Record {
    pub fn appended_at(&self) -> f64 {
        match self {
            Record::Turns { appended_at, .. }
            | Record::Ingest { appended_at, .. }
            | Record::Note { appended_at, .. } => *appended_at,
        }
    }

    /// The kind of write-back that sends the record.
    pub fn write_back(&self) -> WriteBack {
        match self {
            Record::Turns { .. } | Record::Ingest { .. } => WriteBack::Trajectory,
            Record::Note { .. } => WriteBack::Notes,
        }
    }

    /// The turns of the record, or `None` for a note.
    pub fn batch(&self) -> Option<&TrajectoryBatch> {
        match self {
            Record::Turns { batch, .. } | Record::Ingest { batch, .. } => Some(batch),
            Record::Note { .. } => None,
        }
    }
}

/// A reader of the logs with its own cursor in each stream. The trim waits
/// for each one. Only a writer's backlog is an unsent write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsumerId {
    /// A source of the mount that writes back, by its name.
    Writer(String),
    /// The read tracker of the mount, which finds the files that the agent read.
    ReadSignals,
}

impl ConsumerId {
    /// The name of its cursor file. The prefix keeps a writer's cursor apart
    /// from each other consumer's, whatever its source is named.
    pub(crate) fn cursor_name(&self) -> String {
        match self {
            ConsumerId::Writer(name) => format!("writer_{name}"),
            ConsumerId::ReadSignals => "reader_signals".to_owned(),
        }
    }
    /// Its name in logs, in `status`, and in `writers/`. A source name has no
    /// `@`, so no writer can have the label of another consumer.
    pub(crate) fn label(&self) -> String {
        match self {
            ConsumerId::Writer(name) => name.clone(),
            ConsumerId::ReadSignals => "@read-signals".to_owned(),
        }
    }
}

/// How far one consumer has read one log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// The first seq that the writer has not sent.
    pub next: u64,
    /// The seqs of the group in flight, saved before its first send, so a send
    /// again after a failure or a crash covers the same records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sending: Option<(u64, u64)>,
}

/// The write-back queue of one mount, in its folder `mounts/<name>/`. Only
/// the queue actor appends ([`crate::QueueHandle`]), so two appends never take
/// the same seq.
#[derive(Clone, Debug)]
pub struct Queue {
    root: PathBuf,
    /// Whether each read of a transcript counts its session in `notes.json`.
    pub(crate) extraction: bool,
}

impl Queue {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Queue {
            root: root.into(),
            extraction: false,
        }
    }

    /// The queue of a mount whose config turns on `extraction`, so that the
    /// due rule of the note requests has a count.
    pub fn with_extraction(mut self, extraction: bool) -> Self {
        self.extraction = extraction;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Append `record` to the log of `stream`, and give its seq. The file is
    /// synced, with its folder, before this returns.
    pub(crate) fn append(&self, stream: &SessionId, record: &Record) -> io::Result<u64> {
        let seq = self.log_end(stream)?;
        self.write_json(&self.record_file(stream, seq), record)?;
        Ok(seq)
    }

    /// The seq that the next append to `stream` takes.
    pub(crate) fn log_end(&self, stream: &SessionId) -> io::Result<u64> {
        Ok(self.seqs(stream)?.last().map_or(0, |seq| seq + 1))
    }

    /// The end of the log of each stream on disk. While a queue actor runs,
    /// an append can move it.
    pub fn log_ends(&self) -> io::Result<BTreeMap<SessionId, u64>> {
        let mut ends = BTreeMap::new();
        for stream in self.try_streams()? {
            let end = self.log_end(&stream)?;
            ends.insert(stream, end);
        }
        Ok(ends)
    }

    /// The seqs of the log of `stream`, sorted. A file whose name is not a seq
    /// is not a record, so it is skipped.
    fn seqs(&self, stream: &SessionId) -> io::Result<Vec<u64>> {
        let mut seqs: Vec<u64> = try_queued_files(&self.log_dir(stream))?
            .iter()
            .filter_map(|path| {
                path.file_name()?
                    .to_str()?
                    .strip_suffix(".json")?
                    .parse()
                    .ok()
            })
            .collect();
        seqs.sort_unstable();
        Ok(seqs)
    }

    pub(crate) fn write_json<T: Serialize>(&self, path: &Path, value: &T) -> io::Result<()> {
        let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        self.write(path, &bytes)
    }

    /// Up to `limit` records of `stream` from seq `from` on, oldest first. A
    /// record that does not parse is logged and passed over.
    pub(crate) fn read_records(
        &self,
        stream: &SessionId,
        from: u64,
        limit: usize,
    ) -> io::Result<Vec<(u64, Record)>> {
        let mut out = Vec::new();
        for seq in self
            .seqs(stream)?
            .into_iter()
            .filter(|seq| *seq >= from)
            .take(limit)
        {
            let bytes = match std::fs::read(self.record_file(stream, seq)) {
                Ok(bytes) => bytes,
                // The queue actor's trim can remove it between the list and the read.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            match serde_json::from_slice(&bytes) {
                Ok(record) => out.push((seq, record)),
                Err(error) => {
                    tracing::error!(
                        "sync: record {seq} of stream {stream} does not parse: {error}"
                    );
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn read_cursor(
        &self,
        stream: &SessionId,
        consumer: &ConsumerId,
    ) -> io::Result<Cursor> {
        read_json(&self.cursor_file(stream, consumer)).map(Option::unwrap_or_default)
    }

    pub(crate) fn save_cursor(
        &self,
        stream: &SessionId,
        consumer: &ConsumerId,
        cursor: Cursor,
    ) -> io::Result<()> {
        self.write_json(&self.cursor_file(stream, consumer), &cursor)
    }

    /// Delete the records that every consumer in `consumers` has passed.
    /// Remove a stream that every consumer has passed, that has no transcript
    /// left to read, and whose last record and count are older than `idle`, so
    /// the folder of each stream ever seen does not stay.
    pub(crate) fn trim_sent_records(&self, consumers: &[ConsumerId], idle: Duration, now: f64) {
        for stream in self.streams() {
            if let Err(error) = self.trim_stream(&stream, consumers, idle, now) {
                tracing::error!("sync: could not trim stream {stream}: {error}");
            }
        }
        match std::fs::remove_dir_all(self.removing_dir()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                tracing::error!("sync: could not remove the trimmed streams: {error}");
            }
            _ => {}
        }
    }

    fn trim_stream(
        &self,
        stream: &SessionId,
        consumers: &[ConsumerId],
        idle: Duration,
        now: f64,
    ) -> io::Result<()> {
        let seqs = self.seqs(stream)?;
        let newest = seqs.last().copied();
        let end = newest.map_or(0, |seq| seq + 1);
        let mut sent = end;
        for consumer in consumers {
            sent = sent.min(self.read_cursor(stream, consumer)?.next);
        }
        // The newest record stays, because its seq gives the next one.
        for seq in seqs
            .into_iter()
            .filter(|seq| *seq < sent && Some(*seq) != newest)
        {
            match std::fs::remove_file(self.record_file(stream, seq)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        // A hook stream stays while its transcript exists: its `transcript.json`
        // goes with the folder, so a read after a resume would start at byte 0.
        if sent < end || self.has_transcript(stream)? {
            return Ok(());
        }
        let record_at = match self.read_records(stream, end.saturating_sub(1), 1)?.first() {
            Some((_, record)) => Some(record.appended_at()),
            None if end == 0 => None,
            // A newest record that does not parse stays.
            None => return Ok(()),
        };
        // A stream with no transcript stays while its count changes.
        let count_at = self
            .read_notes_count(stream)
            .map_err(io::Error::other)?
            .map(|count| count.updated_at);
        let last_at = record_at.into_iter().chain(count_at).reduce(f64::max);
        if last_at.is_none_or(|at| now - at >= idle.as_secs_f64()) {
            // One rename takes the whole folder away, so a writer never sees
            // its records without its cursors.
            self.create_dir(&self.removing_dir())?;
            std::fs::rename(
                self.stream_dir(stream),
                self.removing_dir().join(stream.as_str()),
            )?;
        }
        Ok(())
    }
}

/// The JSON file at `path`, or `None` when there is no such file.
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The writes of one mount that some writer has not sent, as `status` shows
/// them and `delete` weighs them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentWrites {
    /// For each writer, the records it has not sent, added up, or each record
    /// in a log when no writer is known. Also each stream whose transcript has
    /// text that the engine has not read yet, unless the mount is known to have
    /// no writer.
    pub queued: usize,
    /// The groups in each writer's `terminal/` and `redrive/`.
    pub terminal: usize,
    /// The streams that hold a record or a hook that is not sent.
    pub streams: usize,
}

impl UnsentWrites {
    /// Count from disk, for the writers `writers`. `None` means that the
    /// writers are not known, as for a mount that waits for `bind`, that
    /// failed, or whose config does not parse: then each record and each
    /// unread transcript counts, because no cursor tells what was sent. With
    /// no writer, nothing is queued, but a group that an old writer left in
    /// `terminal/` or `redrive/` still counts. A folder that cannot be read is
    /// an error, because its files are unknown.
    pub fn count(queue: &Queue, writers: Option<&[String]>) -> io::Result<Self> {
        let mut unsent = UnsentWrites::default();
        let sends = writers.is_none_or(|writers| !writers.is_empty());
        let streams = if sends {
            queue.try_streams()?
        } else {
            Vec::new()
        };
        for stream in streams {
            let end = queue.log_end(&stream)?;
            let mut waiting = 0;
            match writers {
                None => waiting += queue.seqs(&stream)?.len(),
                Some(writers) => {
                    for writer in writers {
                        let next = queue
                            .read_cursor(&stream, &ConsumerId::Writer(writer.clone()))?
                            .next;
                        waiting += usize::try_from(end.saturating_sub(next)).unwrap_or(usize::MAX);
                    }
                }
            }
            waiting += usize::from(queue.unread_text(&stream)?);
            unsent.queued += waiting;
            unsent.streams += usize::from(waiting > 0);
        }
        for writer in queue.try_writers()? {
            unsent.terminal += try_queued_files(&queue.terminal_dir(&writer))?.len();
            unsent.terminal += try_queued_files(&queue.redrive_dir(&writer))?.len();
        }
        Ok(unsent)
    }
}

/// The number of records of `stream` that `keep` keeps, read in pages from
/// `from` until a page reaches `until`.
pub(crate) fn count_records(
    queue: &Queue,
    stream: &SessionId,
    mut from: u64,
    until: u64,
    keep: impl Fn(&Record) -> bool,
) -> io::Result<usize> {
    let mut count = 0;
    while from < until {
        let records = queue.read_records(stream, from, MAX_GROUP_RECORDS)?;
        let Some((last, _)) = records.last() else {
            break;
        };
        from = last.saturating_add(1);
        count += records.iter().filter(|(_, record)| keep(record)).count();
    }
    Ok(count)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::harness::Harness;
    use serde_json::{Value, json};

    pub(crate) fn scratch() -> Queue {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "acm-queue-{}-{}/mounts/team",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Queue::new(root)
    }

    pub(crate) fn cleanup(queue: &Queue) {
        let _ = std::fs::remove_dir_all(queue.root().parent().unwrap().parent().unwrap());
    }

    pub(crate) fn writer(name: &str) -> String {
        name.to_string()
    }

    fn writer_id(name: &str) -> ConsumerId {
        ConsumerId::Writer(writer(name))
    }

    /// A Claude transcript with `prompts` typed prompts, and its Stop payload.
    pub(crate) fn transcript(queue: &Queue, stream: &str, prompts: &[&str]) -> Value {
        let path = queue.root().join(format!("{stream}.jsonl"));
        let lines: String = prompts
            .iter()
            .enumerate()
            .map(|(n, text)| {
                format!(
                    "{}\n",
                    json!({"type": "user", "uuid": format!("u{n}"), "promptSource": "typed",
                           "message": {"content": text}})
                )
            })
            .collect();
        std::fs::write(&path, lines).unwrap();
        json!({"hook_event_name": "Stop", "session_id": stream,
               "transcript_path": path.to_string_lossy()})
    }

    pub(crate) fn texts(queue: &Queue, stream: &SessionId) -> Vec<Vec<String>> {
        queue
            .read_records(stream, 0, 100)
            .unwrap()
            .into_iter()
            .map(|(_, record)| {
                record
                    .batch()
                    .unwrap()
                    .turns
                    .iter()
                    .map(|turn| turn.text.clone())
                    .collect()
            })
            .collect()
    }

    fn record_at(appended_at: f64) -> Record {
        Record::Ingest {
            appended_at,
            batch: TrajectoryBatch::new(SessionId::try_from("s1").unwrap(), Vec::new()),
        }
    }

    #[test]
    fn records_come_back_in_the_order_of_their_appends() {
        let queue = scratch();
        let stream = SessionId::try_from("s1").unwrap();
        for at in [0.0, 1.0, 2.0] {
            queue.append(&stream, &record_at(at)).unwrap();
        }

        let read: Vec<(u64, f64)> = queue
            .read_records(&stream, 1, 10)
            .unwrap()
            .into_iter()
            .map(|(seq, record)| (seq, record.appended_at()))
            .collect();

        assert_eq!(read, [(1, 1.0), (2, 2.0)]);
        assert_eq!(queue.log_end(&stream).unwrap(), 3);
        cleanup(&queue);
    }

    #[test]
    fn a_trim_keeps_the_newest_record_so_the_next_seq_does_not_start_again() {
        let queue = scratch();
        let stream = SessionId::try_from("s1").unwrap();
        for at in [0.0, 1.0, 2.0] {
            queue.append(&stream, &record_at(at)).unwrap();
        }
        let sent = Cursor {
            next: 3,
            sending: None,
        };
        queue.save_cursor(&stream, &writer_id("a"), sent).unwrap();

        queue.trim_sent_records(&[writer_id("a")], Duration::from_secs(3600), 10.0);

        let left: Vec<u64> = queue
            .read_records(&stream, 0, 10)
            .unwrap()
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(left, [2]);
        assert_eq!(queue.append(&stream, &record_at(3.0)).unwrap(), 3);
        cleanup(&queue);
    }

    #[test]
    fn a_trim_deletes_only_what_every_writer_has_sent() {
        let queue = scratch();
        let stream = SessionId::try_from("s1").unwrap();
        for at in 0..4 {
            let record = Record::Turns {
                appended_at: f64::from(at),
                read_to: 0,
                batch: TrajectoryBatch::new(SessionId::try_from("s1").unwrap(), Vec::new()),
            };
            queue.append(&stream, &record).unwrap();
        }
        let cursor = |next| Cursor {
            next,
            sending: None,
        };
        queue
            .save_cursor(&stream, &writer_id("a"), cursor(3))
            .unwrap();
        queue
            .save_cursor(&stream, &writer_id("b"), cursor(1))
            .unwrap();

        queue.trim_sent_records(&["a", "b", "c"].map(writer_id), Duration::ZERO, 10.0);
        assert_eq!(
            queue.read_records(&stream, 0, 10).unwrap().len(),
            4,
            "c has sent nothing"
        );

        queue
            .save_cursor(&stream, &writer_id("c"), cursor(2))
            .unwrap();
        queue.trim_sent_records(&["a", "b", "c"].map(writer_id), Duration::ZERO, 10.0);
        let left: Vec<u64> = queue
            .read_records(&stream, 0, 10)
            .unwrap()
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(left, [1, 2, 3], "b has sent only 0");
        cleanup(&queue);
    }

    #[test]
    fn a_stream_that_every_writer_has_sent_goes_once_it_is_idle() {
        let queue = scratch();
        let stream = SessionId::try_from("s1").unwrap();
        let record = Record::Turns {
            appended_at: 100.0,
            read_to: 0,
            batch: TrajectoryBatch::new(SessionId::try_from("s1").unwrap(), Vec::new()),
        };
        queue.append(&stream, &record).unwrap();
        let sent = Cursor {
            next: 1,
            sending: None,
        };
        queue.save_cursor(&stream, &writer_id("a"), sent).unwrap();
        let idle = Duration::from_secs(60);

        queue.trim_sent_records(&[writer_id("a")], idle, 159.0);
        assert!(queue.stream_dir(&stream).exists(), "not idle yet");

        queue.trim_sent_records(&[writer_id("a")], idle, 160.0);
        assert!(!queue.stream_dir(&stream).exists());
        cleanup(&queue);
    }

    #[test]
    fn a_hook_session_stays_while_its_transcript_exists_and_goes_once_it_is_gone() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["one"]);
        let stream = queue
            .record_hook(Harness::Claude, &payload, None, None)
            .unwrap()
            .unwrap();
        queue.read_hooks(1.0);
        let sent = Cursor {
            next: 1,
            sending: None,
        };
        queue.save_cursor(&stream, &writer_id("a"), sent).unwrap();

        queue.trim_sent_records(&[writer_id("a")], Duration::ZERO, 10.0);
        assert!(
            queue.transcript_file(&stream).exists(),
            "a resumed stream reads on from its offset"
        );

        std::fs::remove_file(payload["transcript_path"].as_str().unwrap()).unwrap();
        queue.trim_sent_records(&[writer_id("a")], Duration::ZERO, 10.0);
        assert!(!queue.stream_dir(&stream).exists());
        assert!(!queue.removing_dir().exists());
        cleanup(&queue);
    }

    #[test]
    fn a_stream_with_no_record_and_no_transcript_goes_once_its_count_is_idle() {
        let queue = scratch();
        let payload =
            crate::notes::tests::tool_end_payload(&queue, &[crate::notes::tests::answer(40)]);
        queue
            .tool_end(Harness::Claude, &payload, None, 100.0)
            .unwrap();
        let stream = SessionId::try_from("s1").unwrap();
        let idle = Duration::from_secs(60);

        queue.trim_sent_records(&[writer_id("a")], idle, 159.0);
        assert!(queue.stream_dir(&stream).exists(), "the count is in use");

        queue.trim_sent_records(&[writer_id("a")], idle, 160.0);
        assert!(!queue.stream_dir(&stream).exists());
        cleanup(&queue);
    }

    #[test]
    fn a_stream_with_no_record_stays_while_its_transcript_exists() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["one"]);
        let stream = queue
            .record_hook(Harness::Claude, &payload, None, None)
            .unwrap()
            .unwrap();

        queue.trim_sent_records(&[], Duration::ZERO, 10.0);
        assert!(queue.transcript_file(&stream).exists());

        std::fs::remove_file(payload["transcript_path"].as_str().unwrap()).unwrap();
        queue.trim_sent_records(&[], Duration::ZERO, 10.0);
        assert!(!queue.stream_dir(&stream).exists());
        cleanup(&queue);
    }

    #[test]
    fn unsent_writes_count_unread_text_only_when_the_queue_has_a_writer() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["one"]);
        queue
            .record_hook(Harness::Claude, &payload, None, None)
            .unwrap();

        assert_eq!(
            UnsentWrites::count(&queue, Some(&[writer("a")]))
                .unwrap()
                .queued,
            1
        );
        assert_eq!(
            UnsentWrites::count(&queue, Some(&[])).unwrap(),
            UnsentWrites::default(),
            "no writer sends the text"
        );
        assert_eq!(
            UnsentWrites::count(&queue, None).unwrap().queued,
            1,
            "a mount that waits for `bind` can still send the text"
        );
        cleanup(&queue);
    }

    #[test]
    fn unsent_writes_count_each_writer_its_records_and_the_unread_transcripts() {
        let queue = scratch();
        let payload = transcript(&queue, "s1", &["one"]);
        let stream = queue
            .record_hook(Harness::Claude, &payload, None, None)
            .unwrap()
            .unwrap();
        queue.read_hooks(2.0);
        let payload = transcript(&queue, "s1", &["one", "two"]);
        queue
            .record_hook(Harness::Claude, &payload, None, None)
            .unwrap();
        queue
            .save_cursor(
                &stream,
                &writer_id("a"),
                Cursor {
                    next: 1,
                    sending: None,
                },
            )
            .unwrap();

        let unsent = UnsentWrites::count(&queue, Some(&[writer("a"), writer("b")])).unwrap();

        assert_eq!(
            unsent,
            UnsentWrites {
                queued: 2, // b has not sent record 0, and "two" is not read yet
                terminal: 0,
                streams: 1,
            }
        );
        cleanup(&queue);
    }
}
