//! When a note is due for a session, and the record of each saved note. Each
//! read of a transcript adds its new message text to the count of its stream
//! in `streams/<id>/notes.json`, and so does each ingest batch of an
//! integration ([`Queue::note_count`]). The tool-end hooks, the turn-end hook
//! of Kiro, and the ingest hook apply the due rule to it
//! ([`NotesCount::take_request`]). A saved note is one [`Record::Note`] in the
//! log of its stream.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stash_backend::{NoteCopy, SessionId};

use crate::capture::{Transcript, after_attach, complete_lines, session_of, transcript_path_of};
use crate::error::Result;
use crate::harness::Harness;
use crate::queue::{Queue, Record, read_json};

/// N: a note is due after this many tokens of new message text since the
/// last request or the last note.
const NOTE_TOKENS: u64 = 45_000;
/// The characters of message text in one token, as the count takes them.
const CHARS_PER_TOKEN: usize = 4;
/// The first sentence of each request. A reader finds it to leave the
/// request out of the turns.
pub(crate) const REQUEST_START: &str = stash_prompts::CHECKPOINT_START;

/// The tool of `stash mcp` that saves a note.
pub const SAVE_NOTE_TOOL: &str = "save_note";

/// `template` with the names in `context`. The templates are part of the
/// binary and their tests render them, so a failure is logged, not returned.
fn rendered(template: &str, context: stash_prompts::Value) -> String {
    stash_prompts::render(template, context).unwrap_or_else(|error| {
        tracing::error!("a note template did not render: {error}");
        String::new()
    })
}

/// A request for a note, for the agent of one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request;

impl Request {
    /// The text that the agent gets. The daemon does not know if the agent has
    /// the `stash` MCP server, so the text names no way to save a note: the
    /// Note-taking section of the steering names the one that the agent has.
    pub fn text(&self) -> String {
        rendered(
            stash_prompts::CHECKPOINT,
            stash_prompts::context! { start => REQUEST_START },
        )
    }
}

/// The count of one session, as `notes.json` keeps it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct NotesCount {
    /// The tokens of new message text since the last request or note.
    pub(crate) tokens: u64,
    /// The byte after the last complete line of the transcript that the
    /// count read.
    offset: u64,
    /// When the count last changed, in epoch seconds.
    pub(crate) updated_at: f64,
    /// The daemon saved a note of the session since the last count, so the
    /// next read that finds new text does not count it, as for a
    /// `stash note save` in the transcript. The next count of an integration
    /// clears it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    saved: bool,
}

impl NotesCount {
    /// Add the message text of `transcript` past the offset, at
    /// [`CHARS_PER_TOKEN`] characters for each token. The text written before
    /// `since` does not count. A `stash note save` call starts the count again,
    /// because the note covers what came before it.
    fn read(
        &mut self,
        reader: &dyn Transcript,
        transcript: &Path,
        since: Option<f64>,
    ) -> io::Result<()> {
        let length = match fs::metadata(transcript) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        // A transcript shorter than the offset was rewritten. The count goes
        // on from its end, so no text counts twice.
        let (entries, offset) = complete_lines(transcript, self.offset.min(length))?;
        self.offset = offset;
        if (self.saved && !entries.is_empty()) || reader.saves_a_note(&entries) {
            self.saved = false;
            self.tokens = 0;
            return Ok(());
        }
        let chars: usize = reader
            .capture_records(&entries, 0.0)
            .iter()
            .filter(|record| after_attach(record, since))
            .map(|record| record.text.chars().count())
            .sum();
        let tokens = u64::try_from(chars / CHARS_PER_TOKEN).unwrap_or(u64::MAX);
        self.tokens = self.tokens.saturating_add(tokens);
        Ok(())
    }

    /// Add `chars` characters of the message text of an ingest batch. A note
    /// saved since the last count does not drop the batch, because a batch
    /// holds several turns, and the work after the note is in it too. Its text
    /// before the note also counts, so the next request can come one batch
    /// early, and never late.
    fn add_chars(&mut self, chars: usize) {
        self.saved = false;
        let tokens = u64::try_from(chars / CHARS_PER_TOKEN).unwrap_or(u64::MAX);
        self.tokens = self.tokens.saturating_add(tokens);
    }

    /// Whether a note is due. A request starts the count again, so a request
    /// that the agent does not follow comes back only after N more tokens.
    fn take_request(&mut self) -> bool {
        let due = self.tokens >= NOTE_TOKENS;
        if due {
            self.tokens = 0;
        }
        due
    }
}

impl Queue {
    pub(crate) fn read_notes_count(&self, stream: &SessionId) -> Result<Option<NotesCount>> {
        Ok(read_json(&self.notes_file(stream))?)
    }

    /// [`NotesCount::read`] on the count of `stream`, a session of `harness`.
    pub(crate) fn count_text(
        &self,
        stream: &SessionId,
        harness: Harness,
        transcript: &Path,
        since: Option<f64>,
        now: f64,
    ) -> Result<()> {
        let reader = harness.transcript();
        Ok(self.update_notes_count(stream, now, |count| count.read(&*reader, transcript, since))??)
    }

    /// Add the `chars` of the message text of an ingest batch of `stream`, and
    /// give the request when a note is due. Only a mount with extraction keeps
    /// a count.
    pub(crate) fn note_count(
        &self,
        stream: &SessionId,
        chars: usize,
        now: f64,
    ) -> Result<Option<Request>> {
        if !self.extraction {
            return Ok(None);
        }
        let due = self.update_notes_count(stream, now, |count| {
            count.add_chars(chars);
            count.take_request()
        })?;
        Ok(due.then_some(Request))
    }

    /// The request for `stream` when a note is due.
    pub(crate) fn take_request(&self, stream: &SessionId, now: f64) -> Result<Option<Request>> {
        let due = self.update_notes_count(stream, now, NotesCount::take_request)?;
        Ok(due.then_some(Request))
    }

    /// Count the new text of the session of a tool-end hook `payload` of
    /// `harness`, and give the request when a note is due. It captures no
    /// turn, because a read in the middle of a turn would split the turn for
    /// the write-back. Claude Code and Codex mark the hook of a subagent with
    /// `agent_id`. A subagent's call counts nothing and gets no request: Codex
    /// names the subagent's own transcript under the session of its parent,
    /// and a read of it would move the count into another file. The main agent
    /// gets the request at its next call.
    pub(crate) fn tool_end(
        &self,
        harness: Harness,
        payload: &Value,
        since: Option<f64>,
        now: f64,
    ) -> Result<Option<Request>> {
        let Some(transcript) = transcript_path_of(payload) else {
            return Ok(None);
        };
        if payload.get("agent_id").is_some() {
            return Ok(None);
        }
        let stream = session_of(payload)?;
        self.count_text(&stream, harness, &transcript, since, now)?;
        self.take_request(&stream, now)
    }

    /// Start the count of `stream` again, because a note of the session was
    /// saved. The text that the count has not read yet came before the note,
    /// so the next read drops it.
    pub(crate) fn note_saved(&self, stream: &SessionId, now: f64) -> Result<()> {
        self.update_notes_count(stream, now, |count| {
            count.tokens = 0;
            count.saved = true;
        })
    }

    pub(crate) fn append_note(&self, stream: &SessionId, note: NoteCopy, now: f64) -> Result<()> {
        let record = Record::Note {
            appended_at: now,
            note,
        };
        self.append(stream, &record)?;
        Ok(())
    }

    fn update_notes_count<T>(
        &self,
        stream: &SessionId,
        now: f64,
        change: impl FnOnce(&mut NotesCount) -> T,
    ) -> Result<T> {
        let old = self.read_notes_count(stream)?.unwrap_or_default();
        let mut count = old.clone();
        let result = change(&mut count);
        if count != old {
            count.updated_at = now;
            self.write_json(&self.notes_file(stream), &count)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::queue::tests::{cleanup, scratch};
    use serde_json::json;

    #[test]
    fn the_user_guide_shows_the_note_template_word_for_word() {
        let guide = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/user/commands.md"
        ));
        assert!(
            guide.contains(&format!("```markdown\n{}\n```", stash_prompts::NOTE_BODY)),
            "docs/user/commands.md must show NOTE_BODY"
        );
    }

    /// A Claude Code transcript of session `s1` with `entries`, and the
    /// `PostToolUse` payload that names it.
    pub(crate) fn tool_end_payload(queue: &Queue, entries: &[Value]) -> Value {
        let path = queue.root().join("s1.jsonl");
        let lines: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
        std::fs::write(&path, lines).unwrap();
        json!({"hook_event_name": "PostToolUse", "session_id": "s1",
               "transcript_path": path.to_string_lossy(), "tool_name": "Read"})
    }

    /// Add `entries` to the transcript that `payload` names.
    pub(crate) fn append(payload: &Value, entries: &[Value]) {
        let path = payload["transcript_path"].as_str().unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        for entry in entries {
            std::io::Write::write_all(&mut file, format!("{entry}\n").as_bytes()).unwrap();
        }
    }

    /// An assistant entry of the main agent with `chars` characters of text.
    pub(crate) fn answer(chars: usize) -> Value {
        json!({"type": "assistant", "uuid": format!("a{chars}"),
               "message": {"content": [{"type": "text", "text": "x".repeat(chars)}]}})
    }

    fn tokens(queue: &Queue) -> u64 {
        let stream = SessionId::try_from("s1").unwrap();
        queue.read_notes_count(&stream).unwrap().unwrap().tokens
    }

    #[test]
    fn a_note_is_due_after_45000_tokens_of_new_message_text() {
        let queue = scratch();
        let below = 4 * 45_000 - 4;
        let payload = tool_end_payload(
            &queue,
            &[
                answer(below),
                // Thinking, an image, and a subagent's text are not message text.
                json!({"type": "assistant", "uuid": "t1", "message": {"content": [
                    {"type": "thinking", "thinking": "y".repeat(400_000)},
                    {"type": "image", "source": {"data": "z".repeat(400_000)}}]}}),
                json!({"type": "assistant", "uuid": "t2", "isSidechain": true,
                       "message": {"content": [{"type": "text", "text": "w".repeat(400_000)}]}}),
            ],
        );
        let ask = |at: f64| queue.tool_end(Harness::Claude, &payload, None, at).unwrap();

        assert_eq!(ask(1.0), None, "one token short of N");
        assert_eq!(tokens(&queue), 44_999);
        append(&payload, &[answer(4)]);
        let due = ask(2.0);
        let after = ask(3.0);

        cleanup(&queue);
        assert_eq!(due, Some(Request));
        assert_eq!(after, None, "a request starts the count again");
    }

    #[test]
    fn a_subagent_tool_call_gets_no_request() {
        let queue = scratch();
        let main = tool_end_payload(&queue, &[answer(180_000)]);
        let mut subagent = main.clone();
        subagent["agent_id"] = json!("agent-1");
        subagent["agent_type"] = json!("Explore");

        let asked = queue
            .tool_end(Harness::Claude, &subagent, None, 1.0)
            .unwrap();
        let next = queue.tool_end(Harness::Claude, &main, None, 2.0).unwrap();

        cleanup(&queue);
        assert_eq!(asked, None);
        assert_eq!(
            next,
            Some(Request),
            "the next call of the main agent gets it"
        );
    }

    #[test]
    fn a_subagent_tool_call_counts_nothing() {
        let queue = scratch();
        let main = tool_end_payload(&queue, &[answer(1_000)]);
        // Codex names the subagent's own transcript, under the session of its
        // parent.
        let own = queue.root().join("agent-1.jsonl");
        std::fs::write(&own, format!("{}\n", answer(180_000))).unwrap();
        let mut subagent = main.clone();
        subagent["agent_id"] = json!("agent-1");
        subagent["transcript_path"] = json!(own.to_string_lossy());

        queue
            .tool_end(Harness::Claude, &subagent, None, 1.0)
            .unwrap();
        let next = queue.tool_end(Harness::Claude, &main, None, 2.0).unwrap();

        cleanup(&queue);
        assert_eq!(next, None, "the text of the subagent did not count");
    }

    #[test]
    fn a_note_save_starts_the_count_again() {
        let queue = scratch();
        let payload = tool_end_payload(&queue, &[answer(40_000)]);
        queue
            .tool_end(Harness::Claude, &payload, None, 1.0)
            .unwrap();
        append(
            &payload,
            &[
                json!({"type": "assistant", "uuid": "n1", "message": {"content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash",
                     "input": {"command": "stash note save team --topic x <<'EOF'\n## Key facts\n- y\nEOF"}}
                ]}}),
            ],
        );

        queue
            .tool_end(Harness::Claude, &payload, None, 2.0)
            .unwrap();

        let left = tokens(&queue);
        cleanup(&queue);
        assert_eq!(left, 0);
    }

    #[test]
    fn a_saved_note_of_the_session_starts_its_count_again() {
        let queue = scratch();
        let payload = tool_end_payload(&queue, &[answer(40_000)]);
        queue
            .tool_end(Harness::Claude, &payload, None, 1.0)
            .unwrap();

        queue
            .note_saved(&SessionId::try_from("s1").unwrap(), 2.0)
            .unwrap();

        let left = tokens(&queue);
        cleanup(&queue);
        assert_eq!(left, 0);
    }

    #[test]
    fn the_text_before_a_saved_note_does_not_count_at_the_next_read() {
        let queue = scratch();
        let payload = tool_end_payload(&queue, &[answer(4)]);
        queue
            .tool_end(Harness::Claude, &payload, None, 1.0)
            .unwrap();
        // A long step that ends with the note: Kiro reads it only at the turn end.
        append(&payload, &[answer(200_000)]);
        let s1 = SessionId::try_from("s1").unwrap();

        queue.note_saved(&s1, 2.0).unwrap();
        let asked = queue
            .tool_end(Harness::Claude, &payload, None, 3.0)
            .unwrap();
        append(&payload, &[answer(400)]);
        queue
            .tool_end(Harness::Claude, &payload, None, 4.0)
            .unwrap();

        let after = tokens(&queue);
        cleanup(&queue);
        assert_eq!(asked, None, "the text before the note is in the note");
        assert_eq!(after, 100, "the text after the note counts");
    }

    #[test]
    fn a_note_saved_before_the_first_read_drops_the_text_before_it() {
        let queue = scratch();
        let payload = tool_end_payload(&queue, &[answer(200_000)]);

        queue
            .note_saved(&SessionId::try_from("s1").unwrap(), 1.0)
            .unwrap();
        let asked = queue
            .tool_end(Harness::Claude, &payload, None, 2.0)
            .unwrap();

        let left = tokens(&queue);
        cleanup(&queue);
        assert_eq!(asked, None, "{left}");
        assert_eq!(left, 0);
    }

    #[test]
    fn a_note_count_adds_its_characters_and_the_count_past_the_limit_gets_the_request() {
        let queue = scratch().with_extraction(true);
        let s1 = SessionId::try_from("s1").unwrap();

        // 90,000 characters are 22,500 tokens.
        let first = queue.note_count(&s1, 90_000, 1.0).unwrap();
        let second = queue.note_count(&s1, 90_000, 2.0).unwrap();
        let third = queue.note_count(&s1, 90_000, 3.0).unwrap();

        cleanup(&queue);
        assert_eq!(first, None, "22,500 tokens ask for nothing");
        assert_eq!(second, Some(Request), "45,000 tokens ask for a note");
        assert_eq!(third, None, "a request starts the count again");
    }

    #[test]
    fn a_note_count_after_a_saved_note_starts_again_from_that_batch() {
        let queue = scratch().with_extraction(true);
        let s1 = SessionId::try_from("s1").unwrap();
        // 160,000 characters are 40,000 tokens, and 40,000 are 10,000.
        queue.note_count(&s1, 160_000, 1.0).unwrap();

        queue.note_saved(&s1, 2.0).unwrap();
        let asked = queue.note_count(&s1, 40_000, 3.0).unwrap();

        let left = tokens(&queue);
        cleanup(&queue);
        assert_eq!(
            asked, None,
            "the text of the earlier batches is in the note"
        );
        assert_eq!(left, 10_000, "the batch after the note counts");
    }

    #[test]
    fn a_mount_without_extraction_keeps_no_note_count() {
        let queue = scratch();
        let s1 = SessionId::try_from("s1").unwrap();

        let asked = queue.note_count(&s1, 200_000, 1.0).unwrap();

        let count = queue.read_notes_count(&s1).unwrap();
        cleanup(&queue);
        assert_eq!((asked, count), (None, None));
    }

    #[test]
    fn the_text_written_before_the_attach_does_not_count() {
        let queue = scratch();
        let entry = |time: &str| {
            json!({"type": "assistant", "uuid": time, "timestamp": time,
                   "message": {"content": [{"type": "text", "text": "x".repeat(400)}]}})
        };
        let payload = tool_end_payload(
            &queue,
            &[
                entry("2025-12-31T23:00:00.000Z"),
                entry("2026-01-01T00:01:00.000Z"),
            ],
        );

        let attached_at = 1_767_225_600.0; // 2026-01-01T00:00:00Z
        queue
            .tool_end(Harness::Claude, &payload, Some(attached_at), 1.0)
            .unwrap();

        let counted = tokens(&queue);
        cleanup(&queue);
        assert_eq!(counted, 100);
    }

    #[test]
    fn the_request_asks_for_a_note_and_points_to_the_note_taking_section() {
        let request = Request.text();

        assert!(request.starts_with(REQUEST_START), "{request}");
        assert_eq!(
            request,
            "Notes checkpoint: update this session's notes now if the work since the last \
             checkpoint holds anything worth recording; otherwise go on with your work. Follow \
             the Note-taking section of your instructions for what to record, how a note is \
             structured and how to save it."
        );
    }
}
