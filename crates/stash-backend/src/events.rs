use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

/// Unit separator (`\x1f`) between the parts of a content key or a token.
const SEP: char = '\u{1f}';

/// A service-assigned event identifier.
pub type EventId = Arc<str>;

/// AgentCore Memory's limit for a session id.
const MAX_SESSION_ID_BYTES: usize = 100;

/// A session id that fits AgentCore Memory's rule, `[a-zA-Z0-9][a-zA-Z0-9-_]*`
/// of at most 100 characters. Such an id is also a safe folder name, so sync
/// names a stream's folder with it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let mut bytes = value.bytes();
        let valid = value.len() <= MAX_SESSION_ID_BYTES
            && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !valid {
            return Err(format!(
                "a session id must match [a-zA-Z0-9][a-zA-Z0-9-_]* and have at most {MAX_SESSION_ID_BYTES} characters"
            ));
        }
        Ok(SessionId(value))
    }
}

impl TryFrom<&str> for SessionId {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        SessionId::try_from(value.to_string())
    }
}

impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Role {
    #[serde(rename = "USER")]
    User,
    #[serde(rename = "ASSISTANT")]
    Assistant,
    #[serde(rename = "TOOL")]
    Tool,
    #[serde(rename = "OTHER")]
    Other,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
            Role::Other => "OTHER",
        }
    }
}

/// One turn of a trajectory.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Turn {
    pub role: Role,
    pub text: String,
    pub at: SystemTime,
    /// The same each time the turn is read, so it is part of the content key.
    pub id: String,
    /// The directory where a tool call ran, for a `TOOL` turn that capture
    /// knows it for. It stays in the queue for its consumers: no writer sends
    /// it, and it is not part of the content key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

impl Turn {
    pub fn new(role: Role, text: impl Into<String>, at: SystemTime, id: impl Into<String>) -> Self {
        Turn {
            role,
            text: text.into(),
            at,
            id: id.into(),
            cwd: None,
        }
    }

    pub fn with_cwd(self, cwd: Option<PathBuf>) -> Self {
        Turn { cwd, ..self }
    }
}

/// A batch of turns of one session, ingested as one unit.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TrajectoryBatch {
    /// The session that the turns belong to (the `sessionId` of an AgentCore event).
    pub session: SessionId,

    pub turns: Vec<Turn>,
}

impl TrajectoryBatch {
    pub fn new(session: SessionId, turns: Vec<Turn>) -> Self {
        TrajectoryBatch { session, turns }
    }

    /// The same for the same turns of the same session, and so the same on
    /// each retry. It hashes the session, then the id, role, and text of each
    /// turn. The text is NFC-normalized with its whitespace collapsed. The
    /// times are not in it, because a turn with no time of its own gets the
    /// time of the read. It names no destination: [`token_for`](Self::token_for)
    /// adds that.
    pub fn content_key(&self) -> String {
        let mut parts = vec![self.session.as_str().to_string()];
        for turn in &self.turns {
            parts.push(turn.id.clone());
            parts.push(turn.role.as_str().to_string());
            let text: String = turn.text.nfc().collect();
            parts.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        sha256_hex(parts.join(&SEP.to_string()).as_bytes())
    }

    /// The idempotency token of this batch in the store that `target` names,
    /// for example a memory id and an actor. The same batch to the same place
    /// gives the same token, so a retry is stored once. Another place gives
    /// another token, so two writers to one store do not drop each other's
    /// batches.
    pub fn token_for(&self, target: &[&str]) -> String {
        token(target, &self.content_key())
    }

    pub fn latest(&self) -> Option<SystemTime> {
        self.turns.iter().map(|e| e.at).max()
    }
}

/// `<store>:<name>`, the `stash_key` of the copy of the note `name` of the
/// local store `store`.
pub fn note_key(store: &str, name: &str) -> String {
    format!("{store}:{name}")
}

/// Whether `key` is the `stash_key` of a note that the local store `store`
/// saved in `session`: `<store>:<session>/<slug>`. A store ID has no `:`, and
/// a session ID has no `/`.
pub fn is_session_note(key: &str, store: &str, session: &SessionId) -> bool {
    let parts = (key.split_once(':'))
        .and_then(|(saved_by, name)| Some((saved_by, name.split_once('/')?.0)));
    parts == Some((store, session.as_str()))
}

/// One note, as a source keeps it: the note file, unchanged.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct NoteCopy {
    /// The ID of the local store that saved the note.
    pub store: String,
    /// The path of the note below `memories/` with no `.md`, which names one
    /// note of the store: `<session>/<slug>`, or `<slug>` with no session.
    pub name: String,
    /// The note file.
    pub text: String,
    pub saved_at: SystemTime,
}

impl NoteCopy {
    /// `<store>:<name>`, the `stash_key` of the copy. The mount that saved the
    /// note finds its own copy by it.
    pub fn key(&self) -> String {
        note_key(&self.store, &self.name)
    }

    /// The SHA-256 of the note file. Two texts of one note have one key and
    /// two hashes.
    pub fn hash(&self) -> String {
        sha256_hex(self.text.as_bytes())
    }

    /// The idempotency token of this text of the note in the place that
    /// `target` names, as [`TrajectoryBatch::token_for`] makes one: the parts
    /// of `target`, the key, and the hash of the text.
    pub fn token_for(&self, target: &[&str]) -> String {
        token(target, &format!("{}{SEP}{}", self.key(), self.hash()))
    }
}

/// The SHA-256 of each part of `target` and then `key`, each one ended by
/// [`SEP`].
fn token(target: &[&str], key: &str) -> String {
    let mut joined = String::new();
    for part in target.iter().chain([&key]) {
        joined.push_str(part);
        joined.push(SEP);
    }
    sha256_hex(joined.as_bytes())
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn at_epoch_secs(at: SystemTime) -> f64 {
    at.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs_f64()
}

pub fn from_epoch_secs(secs: f64) -> SystemTime {
    match Duration::try_from_secs_f64(secs) {
        Ok(d) => UNIX_EPOCH + d,
        Err(_) => UNIX_EPOCH,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_of_a_turn_does_not_change_its_batch_token() {
        let session = SessionId::try_from("s-1").unwrap();
        let turn = Turn::new(Role::Tool, "{}", UNIX_EPOCH, "t");
        let with = TrajectoryBatch::new(
            session.clone(),
            vec![turn.clone().with_cwd(Some("/m".into()))],
        );
        let without = TrajectoryBatch::new(session, vec![turn]);

        assert_eq!(with.token_for(&["memory"]), without.token_for(&["memory"]));
    }

    #[test]
    fn a_turn_with_no_directory_keeps_the_json_that_it_had() {
        let turn = Turn::new(Role::Tool, "{}", UNIX_EPOCH, "t");
        let with = turn.clone().with_cwd(Some("/m".into()));

        let json = serde_json::to_string(&turn).unwrap();
        let read_back: Turn = serde_json::from_str(&json).unwrap();

        assert!(!json.contains("cwd"), "{json}");
        assert_eq!(read_back, turn);
        assert!(
            serde_json::to_string(&with)
                .unwrap()
                .contains(r#""cwd":"/m""#)
        );
    }

    #[test]
    fn a_session_id_is_only_what_agentcore_memory_accepts() {
        let longest = "x".repeat(MAX_SESSION_ID_BYTES);
        for id in [
            "s-1",
            "abc_DEF",
            "4f1c2b9e-7d3a-4c1f-9a7e-2b8d6c5e4f3a",
            &longest,
        ] {
            assert_eq!(SessionId::try_from(id).unwrap().as_str(), id);
        }
        let too_long = "x".repeat(MAX_SESSION_ID_BYTES + 1);
        for id in [
            "",
            ".",
            "..",
            "-s",
            "_s",
            "a.b",
            "tenant/acct-1",
            r"..\x",
            "s\u{1f}1",
            "会話",
            &too_long,
        ] {
            assert!(SessionId::try_from(id).is_err(), "{id:?}");
        }
        assert!(serde_json::from_str::<SessionId>(r#""../outside""#).is_err());
        assert_eq!(
            serde_json::to_string(&SessionId::try_from("s-1").unwrap()).unwrap(),
            r#""s-1""#
        );
    }

    fn one_turn(text: &str, at: f64) -> TrajectoryBatch {
        TrajectoryBatch::new(
            SessionId::try_from("sess-1").unwrap(),
            vec![Turn::new(Role::User, text, from_epoch_secs(at), "t1")],
        )
    }

    #[test]
    fn the_content_key_keeps_its_value_across_releases() {
        // sha256("sess-1\x1ft1\x1fUSER\x1fhello"), computed apart from this
        // code. Inside each token, this key is what stops a resend after a crash
        // from writing an event twice, so a change to the value is almost never
        // the right fix.
        assert_eq!(
            one_turn("hello", 1.0).content_key(),
            "c6b8d683700848dfefd6b2b27487330a4b65af93e3a0e277957b67f3c26c5e9c"
        );
        // A second turn pins the order of the turns.
        let mut two = one_turn("hello", 1.0);
        two.turns.push(Turn::new(
            Role::Assistant,
            "hi  there",
            from_epoch_secs(2.0),
            "t2",
        ));
        assert_eq!(
            two.content_key(),
            "e2404827cc6757dc563bb5a3ebe87ecb9c95ee851134969656723b9a5268b874"
        );
    }

    #[test]
    fn the_content_key_changes_with_the_text_and_not_with_the_time() {
        let key = one_turn("hello", 1.0).content_key();
        assert_eq!(key, one_turn("hello", 1_700_000_000.0).content_key());
        assert_ne!(key, one_turn("world", 1.0).content_key());
    }

    #[test]
    fn the_content_key_ignores_whitespace_and_unicode_normalization() {
        assert_eq!(
            one_turn("  a\t b\n\nc  ", 1.0).content_key(),
            one_turn("a b c", 1.0).content_key()
        );
        // "é" as one code point, and as "e" with a combining accent.
        assert_eq!(
            one_turn("\u{00e9}", 1.0).content_key(),
            one_turn("e\u{0301}", 1.0).content_key()
        );
    }

    #[test]
    fn a_token_names_its_place_and_keeps_its_value_across_releases() {
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());
        let alice = batch.token_for(&["mem-1", "alice"]);
        assert_eq!(
            alice,
            batch.token_for(&["mem-1", "alice"]),
            "a retry dedupes"
        );
        assert_ne!(alice, batch.token_for(&["mem-1", "bob"]), "another writer");
        assert_ne!(alice, batch.token_for(&["mem-2", "alice"]), "another store");
        // sha256("mem-1\x1falice\x1f" + sha256_hex("s-1") + "\x1f"), computed
        // apart from this code. The store dedupes against the tokens that it
        // already holds, so a change to this value writes each retried batch
        // twice.
        assert_eq!(
            alice,
            "39f907d39cfdf45d13980e0aa7c04d8b63953b699b2f4c7ff2f084edc0536311"
        );
    }

    #[test]
    fn a_note_token_names_its_place_and_keeps_its_value_across_releases() {
        let note = NoteCopy {
            store: "s1".into(),
            name: "build-steps".into(),
            text: "# Build steps\n".into(),
            saved_at: UNIX_EPOCH,
        };
        let alice = note.token_for(&["mem-1", "/notes/alice/"]);
        let later = NoteCopy {
            saved_at: from_epoch_secs(9.0),
            ..note.clone()
        };
        assert_eq!(note.key(), "s1:build-steps");
        assert_eq!(
            alice,
            later.token_for(&["mem-1", "/notes/alice/"]),
            "a retry dedupes"
        );
        assert_ne!(alice, note.token_for(&["mem-1", "/notes/bob/"]));
        assert_ne!(alice, note.token_for(&["mem-2", "/notes/alice/"]));
        let next = NoteCopy {
            text: "# Build steps\n\nmore\n".into(),
            ..note.clone()
        };
        assert_ne!(
            alice,
            next.token_for(&["mem-1", "/notes/alice/"]),
            "another text of the note is another copy"
        );
        // sha256("mem-1\x1f/notes/alice/\x1fs1:build-steps\x1f<the hash below>\x1f"),
        // computed apart from this code. A change to this value sends each
        // retried copy twice.
        assert_eq!(
            alice,
            "83b2e20fcf7ad3d9952888d9aec48e03821b99c245815a3c2ef8145e3b5ac3ba"
        );
        assert_eq!(
            note.hash(),
            "87c81d6dff0bc59d59996bcdedd7b3b64a86cab590243239a1fffeb05bae11ba",
            "sha256(\"# Build steps\\n\")"
        );
    }

    #[test]
    fn a_note_key_names_its_session_only_when_both_its_store_and_its_session_match() {
        let s1 = SessionId::try_from("s-1").unwrap();
        let key = |name: &str| note_key("3f9c", name);

        assert!(is_session_note(&key("s-1/build-steps"), "3f9c", &s1));
        assert!(!is_session_note(&key("s-2/build-steps"), "3f9c", &s1));
        assert!(!is_session_note(&key("s-1/build-steps"), "other", &s1));
        assert!(
            !is_session_note(&key("build-steps"), "3f9c", &s1),
            "a note with no session is of no session"
        );
        assert!(
            !is_session_note(&key("s-10/build-steps"), "3f9c", &s1),
            "a session whose ID starts with another is another session"
        );
        assert!(!is_session_note("s-1/build-steps", "3f9c", &s1));
    }

    #[test]
    fn role_wire_strings_are_stable() {
        // These feed the content key; changing one breaks dedupe against
        // events already written.
        assert_eq!(Role::User.as_str(), "USER");
        assert_eq!(Role::Assistant.as_str(), "ASSISTANT");
        assert_eq!(Role::Tool.as_str(), "TOOL");
        assert_eq!(Role::Other.as_str(), "OTHER");
    }

    #[test]
    fn role_serializes_to_its_wire_string() {
        let json = serde_json::to_string(&Role::Assistant).unwrap();
        assert_eq!(json, "\"ASSISTANT\"");
        let back: Role = serde_json::from_str("\"USER\"").unwrap();
        assert_eq!(back, Role::User);
    }

    #[test]
    fn a_batch_reports_its_newest_timestamp() {
        let batch = TrajectoryBatch::new(
            SessionId::try_from("s-1").unwrap(),
            vec![
                Turn::new(Role::User, "first", from_epoch_secs(10.0), "t1"),
                Turn::new(Role::Assistant, "second", from_epoch_secs(30.0), "t2"),
                Turn::new(Role::User, "third", from_epoch_secs(20.0), "t3"),
            ],
        );
        // The newest, not the last in order — a harness may emit out of order.
        assert_eq!(batch.latest(), Some(from_epoch_secs(30.0)));
    }

    #[test]
    fn an_empty_batch_has_no_timestamp_of_its_own() {
        // So the caller substitutes its own clock rather than sending the epoch.
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());
        assert_eq!(batch.latest(), None);
    }

    #[test]
    fn epoch_seconds_round_trip() {
        for secs in [0.0, 1.0, 1_700_000_000.0, 1_700_000_000.5] {
            let back = at_epoch_secs(from_epoch_secs(secs));
            assert_eq!(back, secs, "{secs} did not survive the round trip");
        }
    }

    #[test]
    fn a_nonsensical_timestamp_clamps_instead_of_panicking() {
        // `Duration::from_secs_f64` panics on these; a harness emitting one must
        // not take the daemon down with it.
        for bad in [-1.0, f64::NAN, f64::NEG_INFINITY, f64::INFINITY] {
            assert_eq!(from_epoch_secs(bad), UNIX_EPOCH, "{bad}");
        }
        assert_eq!(at_epoch_secs(UNIX_EPOCH), 0.0);
    }

    #[test]
    fn a_pre_epoch_system_time_reports_zero_rather_than_failing() {
        let before = UNIX_EPOCH - Duration::from_secs(60);
        assert_eq!(at_epoch_secs(before), 0.0);
    }
}
