//! Framework-neutral direct message ingestion: a versioned [`IngestBatch`]
//! that a program such as a Strands agent sends, and its checks. The daemon
//! checks a batch before it answers, and appends it to the log of its stream
//! as one record ([`Queue::append_ingest`]).

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use stash_backend::{Role, SessionId, TrajectoryBatch, Turn, from_epoch_secs};

use crate::error::{Result, SyncError};
use crate::queue::{Queue, Record};
use crate::writer::{self, MAX_MSG_BYTES};

pub const INGEST_VERSION: u32 = 1;
pub const MAX_MESSAGES: usize = 100;
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;
const MAX_ID_BYTES: usize = 256;
const MAX_SOURCE_BYTES: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestBatch {
    pub version: u32,
    pub session_id: SessionId,
    pub batch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub messages: Vec<IngestMessage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestMessage {
    pub id: String,
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<f64>,
}

impl IngestBatch {
    /// The characters of the message text of the batch, which its note count
    /// adds.
    pub(crate) fn chars(&self) -> usize {
        self.messages
            .iter()
            .map(|message| message.content.chars().count())
            .sum()
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != INGEST_VERSION {
            return Err(SyncError::Config(format!(
                "ingest batch version {} is unsupported; expected {INGEST_VERSION}",
                self.version
            )));
        }
        non_empty_bounded("batch_id", &self.batch_id, MAX_ID_BYTES)?;
        if let Some(source) = &self.source {
            non_empty_bounded("source", source, MAX_SOURCE_BYTES)?;
        }
        if self.messages.is_empty() {
            return Err(SyncError::Config(
                "ingest batch messages must not be empty".to_string(),
            ));
        }
        if self.messages.len() > MAX_MESSAGES {
            return Err(SyncError::Config(format!(
                "ingest batch has {} messages; maximum is {MAX_MESSAGES}",
                self.messages.len()
            )));
        }

        let mut ids = HashSet::with_capacity(self.messages.len());
        let mut total = 0usize;
        for (index, message) in self.messages.iter().enumerate() {
            non_empty_bounded(&format!("messages[{index}].id"), &message.id, MAX_ID_BYTES)?;
            if !ids.insert(message.id.as_str()) {
                return Err(SyncError::Config(format!(
                    "messages[{index}].id duplicates an earlier message id"
                )));
            }
            if message.content.trim().is_empty() {
                return Err(SyncError::Config(format!(
                    "messages[{index}].content must not be empty"
                )));
            }
            if message.content.len() > MAX_MSG_BYTES {
                return Err(SyncError::Config(format!(
                    "messages[{index}].content exceeds {MAX_MSG_BYTES} bytes"
                )));
            }
            if message
                .timestamp
                .is_some_and(|timestamp| Duration::try_from_secs_f64(timestamp).is_err())
            {
                return Err(SyncError::Config(format!(
                    "messages[{index}].timestamp must be finite, non-negative, and representable"
                )));
            }
            total = total.saturating_add(message.content.len());
        }
        if total > MAX_BATCH_BYTES {
            return Err(SyncError::Config(format!(
                "ingest batch content exceeds {MAX_BATCH_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

fn non_empty_bounded(field: &str, value: &str, max: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(SyncError::Config(format!("{field} must not be empty")));
    }
    if value.len() > max {
        return Err(SyncError::Config(format!("{field} exceeds {max} bytes")));
    }
    Ok(())
}

/// The one backend batch of `batch`, checked. Each message keeps its role and
/// id; a message with no timestamp gets `received_at`. An ingest batch is one
/// commit unit, so a batch that does not fit in one event is refused here,
/// before the daemon answers, and never split.
pub(crate) fn to_batch(batch: IngestBatch, received_at: f64) -> Result<TrajectoryBatch> {
    batch.validate()?;
    let batch_id = batch.batch_id;
    let turns = batch
        .messages
        .into_iter()
        .map(|message| {
            Turn::new(
                message.role,
                message.content,
                from_epoch_secs(message.timestamp.unwrap_or(received_at)),
                format!("ingest#{batch_id}#{}", message.id),
            )
        })
        .collect();
    let batches = writer::batches(turns, &batch.session_id, MAX_MESSAGES);
    <[TrajectoryBatch; 1]>::try_from(batches)
        .map(|[one]| one)
        .map_err(|batches| {
            SyncError::Config(format!(
                "ingest batch splits into {} backend events; expected exactly one",
                batches.len()
            ))
        })
}

impl Queue {
    /// Check `batch` and append it to the log of its stream as one record.
    /// It is on disk when this returns.
    pub(crate) fn append_ingest(&self, batch: IngestBatch, received_at: f64) -> Result<u64> {
        let stream = batch.session_id.clone();
        let record = Record::Ingest {
            appended_at: received_at,
            batch: to_batch(batch, received_at)?,
        };
        Ok(self.append(&stream, &record)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::tests::{cleanup, scratch};
    use stash_backend::at_epoch_secs;

    fn batch() -> IngestBatch {
        IngestBatch {
            version: INGEST_VERSION,
            session_id: SessionId::try_from("session-1").unwrap(),
            batch_id: "run-1:0-1".to_string(),
            source: Some("strands".to_string()),
            messages: vec![IngestMessage {
                id: "run-1#0".to_string(),
                role: Role::User,
                content: "hello".to_string(),
                timestamp: None,
            }],
        }
    }

    #[test]
    fn validation_rejects_unknown_versions_and_duplicate_message_ids() {
        let mut value = batch();
        value.version = 2;
        assert!(value.validate().is_err());

        let mut value = batch();
        value.messages.push(value.messages[0].clone());
        assert!(value.validate().is_err());
    }

    #[test]
    fn validation_rejects_timestamps_that_cannot_be_event_times() {
        for timestamp in [-1.0, f64::INFINITY, f64::MAX] {
            let mut value = batch();
            value.messages[0].timestamp = Some(timestamp);
            let error = value.validate().expect_err("timestamp must be rejected");
            assert!(
                error.to_string().contains("non-negative"),
                "unexpected error for {timestamp}: {error}"
            );
        }
    }

    #[test]
    fn a_batch_becomes_one_backend_batch_that_keeps_roles_ids_and_times() {
        let mut value = batch();
        value.messages.push(IngestMessage {
            id: "run-1#1".to_string(),
            role: Role::Assistant,
            content: "hi".to_string(),
            timestamp: Some(11.0),
        });

        let converted = to_batch(value, 5.0).unwrap();

        assert_eq!(converted.session.as_str(), "session-1");
        let turns: Vec<_> = converted
            .turns
            .iter()
            .map(|turn| (turn.role, turn.id.as_str(), at_epoch_secs(turn.at)))
            .collect();
        assert_eq!(
            turns,
            [
                (Role::User, "ingest#run-1:0-1#run-1#0", 5.0),
                (Role::Assistant, "ingest#run-1:0-1#run-1#1", 11.0),
            ]
        );
    }

    #[test]
    fn a_batch_that_fails_its_checks_is_refused_before_it_is_converted() {
        let mut value = batch();
        value.messages.clear();
        assert!(to_batch(value, 1.0).is_err());
    }

    #[test]
    fn an_ingest_batch_is_one_record_and_is_on_disk_when_the_append_returns() {
        let queue = scratch();
        let batch = IngestBatch {
            version: INGEST_VERSION,
            session_id: SessionId::try_from("r1").unwrap(),
            batch_id: "run:0".to_string(),
            source: None,
            messages: vec![IngestMessage {
                id: "m0".to_string(),
                role: Role::User,
                content: "from strands".to_string(),
                timestamp: Some(10.0),
            }],
        };

        assert_eq!(queue.append_ingest(batch, 1.0).unwrap(), 0);

        let records = queue
            .clone()
            .read_records(&SessionId::try_from("r1").unwrap(), 0, 10)
            .unwrap();
        assert_eq!(records.len(), 1);
        assert!(matches!(records[0].1, Record::Ingest { .. }));
        cleanup(&queue);
    }
}
