//! What Stash writes back to the bucket, and where.

use serde::Serialize;
use stash_backend::{BackendError, NoteCopy, Result, Role, Timestamp, TrajectoryBatch};

/// A batch of turns as one object, in the shape that a plugin's `ingest`
/// takes: each turn keeps its id and its time.
#[derive(Serialize)]
struct Turns<'a> {
    token: &'a str,
    session: &'a str,
    turns: Vec<Turn<'a>>,
}

#[derive(Serialize)]
struct Turn<'a> {
    id: &'a str,
    role: &'static str,
    text: &'a str,
    at: Timestamp,
}

/// The key and the body of `batch`: `<prefix><date>/<session>/<token>.json`.
/// The date is the day of the newest turn, so a listing by day finds it, and
/// the token makes a retry of the batch write the same key.
pub(crate) fn turns(
    prefix: &str,
    token: &str,
    batch: &TrajectoryBatch,
) -> Result<(String, Vec<u8>)> {
    let latest = batch
        .latest()
        .ok_or_else(|| BackendError::validation().with_code("empty event batch"))?;
    let day = serde_json::to_value(Timestamp(latest))
        .ok()
        .and_then(|at| at.as_str().and_then(|at| at.get(..10)).map(str::to_string))
        .ok_or_else(|| BackendError::validation().with_code("a turn outside the calendar"))?;
    let session = batch.session.as_str();
    let body = Turns {
        token,
        session,
        turns: (batch.turns.iter())
            .map(|turn| Turn {
                id: &turn.id,
                role: role(turn.role),
                text: &turn.text,
                at: Timestamp(turn.at),
            })
            .collect(),
    };
    let body = serde_json::to_vec(&body)
        .map_err(|error| BackendError::validation().with_code(error.to_string()))?;
    Ok((format!("{prefix}{day}/{session}/{token}.json"), body))
}

/// The key of the copy of `note`: `<prefix><store>/<name>.md`. The name is
/// the note's path below `memories/`, `<session>/<slug>` or `<slug>`, and the
/// store ID keeps the notes of two hosts with one mount name apart, as the
/// `stash_key` of a memory does.
pub(crate) fn note_key(prefix: &str, note: &NoteCopy) -> String {
    format!("{prefix}{}/{}.md", note.store, note.name)
}

fn role(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::Other => "other",
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use stash_backend::{SessionId, Turn as Captured};

    use super::*;

    #[test]
    fn a_batch_is_one_object_by_day_and_session_with_each_turn_and_its_time() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_000_000);
        let batch = TrajectoryBatch::new(
            SessionId::try_from("sess-1".to_string()).unwrap(),
            vec![
                // Before midnight, so the key's day is the one of the newest turn.
                Captured::new(
                    Role::User,
                    "run the tests",
                    at - Duration::from_secs(3600),
                    "msg_01",
                ),
                Captured::new(
                    Role::Assistant,
                    "Running them.",
                    at + Duration::from_secs(2),
                    "msg_02",
                ),
            ],
        );

        let (key, body) = turns("stash/turns/", "tok", &batch).unwrap();

        assert_eq!(key, "stash/turns/2026-11-30/sess-1/tok.json");
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["token"], "tok");
        assert_eq!(body["session"], "sess-1");
        assert_eq!(body["turns"][1]["id"], "msg_02");
        assert_eq!(body["turns"][1]["role"], "assistant");
        assert_eq!(body["turns"][1]["text"], "Running them.");
        assert_eq!(body["turns"][1]["at"], "2026-11-30T00:53:22Z");
    }

    #[test]
    fn a_note_is_one_object_by_store_and_name_with_or_without_a_session() {
        let note = |name: &str| NoteCopy {
            store: "3f9c0d".into(),
            name: name.into(),
            text: "# Build steps".into(),
            saved_at: SystemTime::UNIX_EPOCH,
        };

        assert_eq!(
            note_key("stash/notes/", &note("sess-1/build-steps")),
            "stash/notes/3f9c0d/sess-1/build-steps.md"
        );
        assert_eq!(
            note_key("stash/notes/", &note("build-steps")),
            "stash/notes/3f9c0d/build-steps.md",
            "a note with no session"
        );
    }
}
