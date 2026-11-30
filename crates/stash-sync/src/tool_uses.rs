//! A queue consumer that gives the tool calls of each turn to a handler.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use stash_backend::{BackendError, Grouping, SessionId, ToolUse, tool_uses};

use crate::consumer::Consumer;
use crate::queue::{ConsumerId, Record};

/// Best effort: it returns no error, so the cursor moves on either way.
pub type ToolUseHandler =
    Arc<dyn Fn(SessionId, Vec<ToolUse>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Each record goes at once, so the calls of a turn are known when it ends.
const AT_ONCE: Grouping = Grouping {
    min_records: 1,
    idle: std::time::Duration::ZERO,
    max_turns: usize::MAX,
    max_bytes: usize::MAX,
};

/// Its cursor is [`ConsumerId::ReadSignals`].
pub struct ToolUseConsumer {
    handler: ToolUseHandler,
}

impl ToolUseConsumer {
    pub fn new(handler: ToolUseHandler) -> Self {
        ToolUseConsumer { handler }
    }
}

#[async_trait]
impl Consumer for ToolUseConsumer {
    fn id(&self) -> &ConsumerId {
        &ConsumerId::ReadSignals
    }

    fn grouping(&self) -> Grouping {
        AT_ONCE
    }

    async fn handle(&self, records: &[Record]) -> Result<(), BackendError> {
        for record in records {
            let Some(batch) = record.batch() else {
                continue;
            };
            let uses = tool_uses(&batch.turns);
            if uses.is_empty() {
                continue;
            }
            (self.handler)(batch.session.clone(), uses).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::SystemTime;

    use serde_json::json;
    use stash_backend::{Role, ToolCall, TrajectoryBatch, Turn};

    use super::*;

    type Handled = (String, Vec<ToolUse>);

    fn tool_turn(call: &ToolCall) -> Turn {
        Turn::new(
            Role::Tool,
            call.to_json().unwrap(),
            SystemTime::UNIX_EPOCH,
            "t",
        )
    }

    fn turns(session: &str, turns: Vec<Turn>) -> Record {
        Record::Turns {
            appended_at: 0.0,
            read_to: 0,
            batch: TrajectoryBatch::new(SessionId::try_from(session).unwrap(), turns),
        }
    }

    #[tokio::test]
    async fn each_turn_with_tool_calls_reaches_the_handler_with_its_session_and_outputs() {
        let got: Arc<Mutex<Vec<Handled>>> = Arc::default();
        let seen = Arc::clone(&got);
        let handler: ToolUseHandler = Arc::new(move |session, uses| {
            seen.lock()
                .unwrap()
                .push((session.as_str().to_owned(), uses));
            Box::pin(async {})
        });
        let consumer = ToolUseConsumer::new(handler);
        let read = ToolCall::ToolUse {
            name: Some("Read".into()),
            input: json!({ "file_path": "/m/a.md" }),
        };
        let answer = ToolCall::ToolResult {
            name: Some("Read".into()),
            is_error: None,
            output: "# A".into(),
        };
        let prompt = Turn::new(Role::User, "read a", SystemTime::UNIX_EPOCH, "u");

        consumer
            .handle(&[
                turns(
                    "s-1",
                    vec![prompt.clone(), tool_turn(&read), tool_turn(&answer)],
                ),
                turns("s-2", vec![prompt]),
                Record::Ingest {
                    appended_at: 0.0,
                    batch: TrajectoryBatch::new(
                        SessionId::try_from("s-3").unwrap(),
                        vec![tool_turn(&read)],
                    ),
                },
            ])
            .await
            .unwrap();

        let got = got.lock().unwrap().clone();
        let use_of = |output: Option<&str>| ToolUse {
            name: "Read".into(),
            input: json!({ "file_path": "/m/a.md" }),
            output: output.map(Into::into),
            cwd: None,
        };
        assert_eq!(
            got,
            [
                ("s-1".to_owned(), vec![use_of(Some("# A"))]),
                ("s-3".to_owned(), vec![use_of(None)]),
            ],
            "a turn with no tool call does not reach the handler, and the tool \
             calls of an ingest do"
        );
    }
}
