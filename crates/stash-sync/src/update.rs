//! What `stash update` does to the writers of one mount. The daemon runs it
//! after it stops the actor and the queue actor of the mount, so nothing
//! appends and no writer sends. Each change on disk is one rename or one
//! atomic write, so a step that stopped part of the way gives the same result
//! when it runs again.
//!
//! An update changes no cursor of a writer that stays. The queued records of a
//! kind that moves go to its new destination, and the writer passes over the
//! records of a kind that it no longer writes.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use stash_backend::{SessionId, WriteBack};

use crate::consumer::TerminalGroup;
use crate::folder::try_queued_files;
use crate::queue::{ConsumerId, Cursor, Queue, count_records, read_json};

/// Move the failed groups of each kind of `kinds` of `writer` from
/// `terminal/` and `redrive/` into `dequeued/`, which nothing sends.
pub fn dequeue_failed(queue: &Queue, writer: &str, kinds: &[WriteBack]) -> io::Result<()> {
    // `stash redrive` can move a group from `terminal/` to `redrive/` during
    // the move, with no lock. So this reads `terminal/` before `redrive/`, and
    // a file that is gone when it moves the file was moved.
    let dequeued = queue.dequeued_dir(writer);
    for dir in [queue.terminal_dir(writer), queue.redrive_dir(writer)] {
        for path in try_queued_files(&dir)? {
            let Some(group) = read_group(&path)? else {
                continue;
            };
            if group
                .records
                .first()
                .is_some_and(|record| kinds.contains(&record.write_back()))
            {
                move_into(queue, &path, &dequeued)?;
            }
        }
    }
    Ok(())
}

/// Move the records file of the notes of `writer` into `dequeued/`, and give
/// where it went, or `None` when the writer has none. The writer finds the
/// record of a note by its name in this file, so a file that stays sends the
/// next save of a note to its record at the old destination.
/// [`put_back_records`] undoes it.
pub fn dequeue_records(queue: &Queue, writer: &str) -> io::Result<Option<PathBuf>> {
    let records = queue.records_file(writer);
    if !records.try_exists()? {
        return Ok(None);
    }
    move_into(queue, &records, &queue.dequeued_dir(writer))
}

/// Move the records file that [`dequeue_records`] put at `at` back to
/// `writer`.
pub fn put_back_records(queue: &Queue, writer: &str, at: &Path) -> io::Result<()> {
    std::fs::rename(at, queue.records_file(writer))
}

/// The unsent writes of one kind of a writer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KindWrites {
    /// The records of the kind from the cursor of the writer to the end of
    /// each log.
    pub queued: usize,
    /// The groups of the kind in `terminal/` and `redrive/`.
    pub failed: usize,
}

/// The unsent writes of the kind `kind` of `writer`. It changes no file.
pub fn kind_writes(queue: &Queue, writer: &str, kind: WriteBack) -> io::Result<KindWrites> {
    let mut writes = KindWrites::default();
    for dir in [queue.terminal_dir(writer), queue.redrive_dir(writer)] {
        for path in try_queued_files(&dir)? {
            let group = read_group(&path)?;
            writes.failed += usize::from(group.is_some_and(|group| {
                group
                    .records
                    .first()
                    .is_some_and(|record| record.write_back() == kind)
            }));
        }
    }
    let consumer = ConsumerId::Writer(writer.to_owned());
    for (stream, end) in queue.log_ends()? {
        let cursor = queue.read_cursor(&stream, &consumer)?;
        writes.queued += count_records(queue, &stream, cursor.next, end, |record| {
            record.write_back() == kind
        })?;
    }
    Ok(writes)
}

/// The group in the file at `path` of a `terminal/` or a `redrive/`, or
/// `None` when the file is gone or does not parse. A file that does not parse
/// has no kind, so no update moves it.
fn read_group(path: &Path) -> io::Result<Option<TerminalGroup>> {
    match read_json::<TerminalGroup>(path) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::error!("sync: {} does not parse: {error}", path.display());
            Ok(None)
        }
        read => read,
    }
}

/// Start the added writer `writer` at `ends`, the end of each log: its cursor
/// in each stream is there, so it sends no record from before the update.
pub fn start_writer_at(
    queue: &Queue,
    writer: &str,
    ends: &BTreeMap<SessionId, u64>,
) -> io::Result<()> {
    let consumer = ConsumerId::Writer(writer.to_owned());
    for (stream, end) in ends {
        step()?;
        let at_end = Cursor {
            next: *end,
            sending: None,
        };
        queue.save_cursor(stream, &consumer, at_end)?;
    }
    Ok(())
}

/// Move the file at `path` into `dir`, and give its new path. A file that is
/// gone counts as moved, with no new path.
fn move_into(queue: &Queue, path: &Path, dir: &Path) -> io::Result<Option<PathBuf>> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;
    queue.create_dir(dir)?;
    step()?;
    let target = free_name(dir, Path::new(name))?;
    match std::fs::rename(path, &target) {
        Ok(()) => Ok(Some(target)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The path in `dir` for a file named `name`. A file that an earlier update
/// put there keeps its name, and the new one gets the first free number:
/// `records.json`, then `records.1.json`.
fn free_name(dir: &Path, name: &Path) -> io::Result<PathBuf> {
    let target = dir.join(name);
    if !target.try_exists()? {
        return Ok(target);
    }
    let stem = name.file_stem().unwrap_or(name.as_os_str());
    for number in 1..=u32::MAX {
        let mut numbered = stem.to_os_string();
        numbered.push(format!(".{number}"));
        if let Some(extension) = name.extension() {
            numbered.push(".");
            numbered.push(extension);
        }
        let target = dir.join(numbered);
        if !target.try_exists()? {
            return Ok(target);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} has no free name for {}", dir.display(), name.display()),
    ))
}

/// Each change on disk of a job comes after a call of this function. A test
/// stops a job here, as a daemon that stops at that point.
fn step() -> io::Result<()> {
    #[cfg(test)]
    tests::take_step()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::consumer::write_terminal;
    use crate::queue::Record;
    use crate::queue::tests::{cleanup, scratch};
    use crate::redrive;
    use stash_backend::{NoteCopy, Role, TrajectoryBatch, Turn, from_epoch_secs};

    type OnStep = Box<dyn FnMut() -> io::Result<()>>;

    thread_local! {
        /// What each step of a job on this thread runs first.
        static ON_STEP: RefCell<Option<OnStep>> = const { RefCell::new(None) };
    }

    pub(super) fn take_step() -> io::Result<()> {
        ON_STEP.with_borrow_mut(|on_step| on_step.as_mut().map_or(Ok(()), |on_step| on_step()))
    }

    /// Run `job`, with `on_step` at each of its steps.
    fn with_steps<T>(
        on_step: impl FnMut() -> io::Result<()> + 'static,
        job: impl FnOnce() -> T,
    ) -> T {
        ON_STEP.set(Some(Box::new(on_step)));
        let done = job();
        ON_STEP.set(None);
        done
    }

    /// Each file under the mount folder, by its path in it, with its text.
    fn files(queue: &Queue) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let name = path.strip_prefix(root).unwrap().display().to_string();
                    out.insert(name, std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(queue.root(), queue.root(), &mut out);
        out
    }

    /// Run `job` on a new `fixture`, and then again. Then, for each step of
    /// `job`, stop it at that step on a new `fixture`, and run it again. Each
    /// run must end with the files of the first run. Returns those files and
    /// the count of the steps.
    fn stops_and_runs_again(
        fixture: impl Fn() -> Queue,
        job: impl Fn(&Queue) -> io::Result<()>,
    ) -> (BTreeMap<String, String>, usize) {
        let once = fixture();
        job(&once).unwrap();
        let expected = files(&once);
        job(&once).unwrap();
        let again = files(&once);
        cleanup(&once);
        assert_eq!(again, expected, "a second run changes nothing");
        let mut stop: usize = 0;
        loop {
            let queue = fixture();
            let mut left = stop;
            let stops_at_the_step = move || match left.checked_sub(1) {
                Some(fewer) => {
                    left = fewer;
                    Ok(())
                }
                None => Err(io::Error::other("the test stops the job here")),
            };
            let stopped = with_steps(stops_at_the_step, || job(&queue));
            if stopped.is_ok() {
                cleanup(&queue);
                return (expected, stop);
            }
            job(&queue).unwrap();
            let after = files(&queue);
            cleanup(&queue);
            assert_eq!(after, expected, "the run again after a stop at step {stop}");
            stop += 1;
        }
    }

    const AT: f64 = 1_000.0;
    const MEMORY: &str = "memory";

    fn stream(name: &str) -> SessionId {
        SessionId::try_from(name).unwrap()
    }

    fn memory() -> ConsumerId {
        ConsumerId::Writer(MEMORY.to_owned())
    }

    fn batch(stream_name: &str, text: &str) -> TrajectoryBatch {
        let turn = Turn::new(Role::User, text, from_epoch_secs(AT), text);
        TrajectoryBatch::new(stream(stream_name), vec![turn])
    }

    fn turns(stream_name: &str, text: &str) -> Record {
        Record::Turns {
            appended_at: AT,
            read_to: 0,
            batch: batch(stream_name, text),
        }
    }

    fn ingest(stream_name: &str, text: &str) -> Record {
        Record::Ingest {
            appended_at: AT,
            batch: batch(stream_name, text),
        }
    }

    fn copy(name: &str) -> NoteCopy {
        NoteCopy {
            store: "0123456789abcdef0123456789abcdef".into(),
            name: name.into(),
            text: format!("text of {name}"),
            saved_at: UNIX_EPOCH + Duration::from_secs(10),
        }
    }

    fn note(name: &str) -> Record {
        Record::Note {
            appended_at: AT,
            note: copy(name),
        }
    }

    fn group_in(queue: &Queue, dir: &Path, stream_name: &str, seq: u64, record: Record) {
        let group = TerminalGroup {
            stream: stream(stream_name),
            first: seq,
            last: seq,
            records: vec![record],
            error: "refused".into(),
            failed_at: AT,
        };
        write_terminal(queue, dir, &group).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        try_queued_files(dir)
            .unwrap()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    fn name(stream: &str, first: u64, last: u64) -> String {
        format!("{stream}-{first:020}-{last:020}.json")
    }

    const RECORDS: &[u8] = br#"{"y": "record-1"}"#;

    /// The cursor of `memory` in `s1` of [`backlog`]: the turns of seq 1 are
    /// in flight.
    fn in_flight() -> Cursor {
        Cursor {
            next: 1,
            sending: Some((1, 1)),
        }
    }

    /// The writer `memory`, which writes both kinds, with each kind of
    /// unsent write: a group in flight and records in two logs, failed and
    /// redriven groups of each kind, and the records file of its notes.
    fn backlog() -> Queue {
        let queue = scratch();
        let s1 = stream("s1");
        for record in [
            turns("s1", "sent"),
            turns("s1", "in flight"),
            turns("s1", "queued"),
            note("s1/x"),
            ingest("s1", "ingest"),
            turns("s1", "after the barrier"),
        ] {
            queue.append(&s1, &record).unwrap();
        }
        queue.append(&stream("s2"), &note("y")).unwrap();
        queue.save_cursor(&s1, &memory(), in_flight()).unwrap();
        let (terminal, redriven) = (queue.terminal_dir(MEMORY), queue.redrive_dir(MEMORY));
        group_in(&queue, &terminal, "s0", 0, turns("s0", "refused"));
        group_in(&queue, &terminal, "s0", 1, note("s0/refused"));
        group_in(&queue, &redriven, "s0", 2, note("s0/redriven"));
        group_in(&queue, &redriven, "s0", 3, ingest("s0", "redriven"));
        queue.write(&queue.records_file(MEMORY), RECORDS).unwrap();
        queue
    }

    const NOTES: [WriteBack; 1] = [WriteBack::Notes];

    const BOTH: [WriteBack; 2] = [WriteBack::Trajectory, WriteBack::Notes];

    /// What an update does to `memory` when each kind of `kinds` stops or
    /// moves: its failed groups, then its records file.
    fn dequeue(queue: &Queue, kinds: &[WriteBack]) -> io::Result<()> {
        dequeue_failed(queue, MEMORY, kinds)?;
        if kinds.contains(&WriteBack::Notes) {
            dequeue_records(queue, MEMORY)?;
        }
        Ok(())
    }

    fn at(next: u64) -> Cursor {
        Cursor {
            next,
            sending: None,
        }
    }

    /// The cursors of `memory` in `s1` and `s2`, the files of its `dequeued/`,
    /// `terminal/`, and `redrive/`, and whether its records file stays.
    fn writer_state(queue: &Queue) -> ([Cursor; 2], [Vec<String>; 3], bool) {
        let cursor = |name| queue.read_cursor(&stream(name), &memory()).unwrap();
        let dirs = [
            queue.dequeued_dir(MEMORY),
            queue.terminal_dir(MEMORY),
            queue.redrive_dir(MEMORY),
        ];
        let kept = queue.records_file(MEMORY).exists();
        (
            [cursor("s1"), cursor("s2")],
            dirs.map(|dir| names(&dir)),
            kept,
        )
    }

    #[test]
    fn the_end_of_each_log_is_read_from_disk() {
        let queue = backlog();
        std::fs::create_dir_all(queue.stream_dir(&stream("s3"))).unwrap();

        let ends = queue.log_ends().unwrap();

        cleanup(&queue);
        assert_eq!(
            ends,
            BTreeMap::from([(stream("s1"), 6), (stream("s2"), 1), (stream("s3"), 0)])
        );
    }

    #[test]
    fn a_kind_that_moves_takes_its_failed_groups_and_records_file_and_leaves_the_queue_and_the_cursors()
     {
        let queue = backlog();
        let before = queue.read_records(&stream("s1"), 0, 10).unwrap();

        dequeue(&queue, &NOTES).unwrap();

        let (cursors, [dequeued, terminal, redriven], kept) = writer_state(&queue);
        let after = queue.read_records(&stream("s1"), 0, 10).unwrap();
        let records = std::fs::read(queue.dequeued_dir(MEMORY).join("records.json")).unwrap();
        cleanup(&queue);
        assert_eq!(cursors, [in_flight(), at(0)], "no cursor changes");
        assert_eq!(
            dequeued,
            [
                "records.json".to_owned(),
                name("s0", 1, 1),
                name("s0", 2, 2)
            ]
        );
        assert_eq!(terminal, [name("s0", 0, 0)], "a failed turn stays");
        assert_eq!(redriven, [name("s0", 3, 3)], "a redriven ingest stays");
        assert_eq!(after, before, "an update removes no record of a log");
        assert!(
            !kept,
            "a later note gets a new record at its new destination"
        );
        assert_eq!(records, RECORDS);
    }

    #[test]
    fn a_second_move_keeps_each_file_that_the_first_move_put_in_dequeued() {
        let queue = backlog();
        dequeue(&queue, &NOTES).unwrap();
        queue.write(&queue.records_file(MEMORY), b"second").unwrap();
        let terminal = queue.terminal_dir(MEMORY);
        group_in(&queue, &terminal, "s0", 1, note("s0/refused again"));

        dequeue(&queue, &NOTES).unwrap();

        let dequeued = queue.dequeued_dir(MEMORY);
        let files = names(&dequeued);
        let read = |file: &str| std::fs::read(dequeued.join(file)).unwrap();
        let records = [read("records.json"), read("records.1.json")];
        let group = name("s0", 1, 1);
        let groups = [read(&group), read(&group.replace(".json", ".1.json"))];
        cleanup(&queue);
        assert_eq!(
            files,
            [
                "records.1.json".to_owned(),
                "records.json".to_owned(),
                group.replace(".json", ".1.json"),
                group.clone(),
                name("s0", 2, 2),
            ]
        );
        assert_eq!(records, [RECORDS.to_vec(), b"second".to_vec()]);
        assert_ne!(groups[0], groups[1], "each group keeps its own records");
    }

    #[test]
    fn a_records_file_that_an_update_dequeued_goes_back_to_its_writer() {
        let queue = backlog();

        let at = dequeue_records(&queue, MEMORY).unwrap().unwrap();
        let moved = (queue.records_file(MEMORY).exists(), at.is_file());
        put_back_records(&queue, MEMORY, &at).unwrap();

        let records = std::fs::read(queue.records_file(MEMORY)).unwrap();
        let left = names(&queue.dequeued_dir(MEMORY));
        let none = dequeue_records(&scratch(), MEMORY).unwrap();
        cleanup(&queue);
        assert_eq!(moved, (false, true));
        assert_eq!(records, RECORDS);
        assert!(!left.contains(&"records.json".to_owned()), "{left:?}");
        assert_eq!(none, None, "a writer with no records file moves nothing");
    }

    #[test]
    fn a_writer_that_goes_takes_each_failed_group_of_each_kind_and_its_records_file() {
        let queue = backlog();

        dequeue(&queue, &BOTH).unwrap();

        let (_, [dequeued, terminal, redriven], kept) = writer_state(&queue);
        cleanup(&queue);
        assert_eq!(
            dequeued,
            [
                "records.json".to_owned(),
                name("s0", 0, 0),
                name("s0", 1, 1),
                name("s0", 2, 2),
                name("s0", 3, 3),
            ]
        );
        assert!(terminal.is_empty() && redriven.is_empty() && !kept);
    }

    #[test]
    fn the_writes_of_a_kind_are_its_queued_records_and_its_failed_groups_and_the_count_changes_no_file()
     {
        let queue = backlog();
        let before = files(&queue);

        let notes = kind_writes(&queue, MEMORY, WriteBack::Notes).unwrap();
        let turns = kind_writes(&queue, MEMORY, WriteBack::Trajectory).unwrap();
        let other = kind_writes(&queue, "other", WriteBack::Trajectory).unwrap();
        let after = files(&queue);
        cleanup(&queue);

        assert_eq!(after, before);
        // The notes of `s1` and `s2`; the failed and the redriven note.
        assert_eq!(
            notes,
            KindWrites {
                queued: 2,
                failed: 2
            }
        );
        // The turns from the range in flight to the end of `s1`, with the
        // ingest; the failed turn and the redriven ingest.
        assert_eq!(
            turns,
            KindWrites {
                queued: 4,
                failed: 2
            }
        );
        // A writer with no cursor has not sent a record of a log.
        assert_eq!(
            other,
            KindWrites {
                queued: 5,
                failed: 0
            }
        );
    }

    #[test]
    fn a_dequeue_that_stops_at_any_step_and_runs_again_gives_the_same_files() {
        std::thread::scope(|scope| {
            for (kinds, steps) in [(&NOTES[..], 3), (&BOTH[..], 5)] {
                scope.spawn(move || {
                    let (_, taken) = stops_and_runs_again(backlog, |queue| dequeue(queue, kinds));
                    assert_eq!(taken, steps, "{kinds:?}");
                });
            }
        });
    }

    #[test]
    fn a_group_that_a_redrive_moves_during_an_update_is_still_sorted() {
        let queue = backlog();
        let redriving = queue.clone();
        let mut redriven = false;
        let redrive_once = move || {
            if !redriven {
                redriven = true;
                redrive(&redriving);
            }
            Ok(())
        };

        let update = with_steps(redrive_once, || dequeue_failed(&queue, MEMORY, &NOTES));

        let dequeued = names(&queue.dequeued_dir(MEMORY));
        let redriven = names(&queue.redrive_dir(MEMORY));
        cleanup(&queue);
        update.unwrap();
        assert!(dequeued.contains(&name("s0", 1, 1)), "{dequeued:?}");
        assert!(
            redriven.contains(&name("s0", 0, 0)),
            "the failed turn stays: {redriven:?}"
        );
    }

    /// Two streams, each with a record, and the cursors of `memory` in both.
    fn two_streams() -> Queue {
        let queue = scratch();
        for name in ["s1", "s2"] {
            queue.append(&stream(name), &ingest(name, "one")).unwrap();
            queue.save_cursor(&stream(name), &memory(), at(1)).unwrap();
        }
        queue
    }

    #[test]
    fn an_added_writer_starts_at_the_end_of_each_log_also_after_a_stop() {
        let added = || ConsumerId::Writer("added".to_owned());
        let (files, steps) = stops_and_runs_again(two_streams, |queue| {
            start_writer_at(queue, "added", &queue.log_ends()?)
        });
        assert_eq!(steps, 2);
        let cursor = |name: &str| {
            let file = Queue::new("")
                .cursor_file(&stream(name), &added())
                .display()
                .to_string();
            files.get(&file).cloned()
        };
        assert_eq!(cursor("s1"), Some(r#"{"next":1}"#.to_owned()));
        assert_eq!(cursor("s2"), Some(r#"{"next":1}"#.to_owned()));
    }
}
