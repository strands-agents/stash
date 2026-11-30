#![forbid(unsafe_code)]

//! # stash-sync
//!
//! The write-back engine. It either reads conversation turns from the
//! transcripts of harnesses, takes
//! batches that a program such as a Strands agent sends, and writes both to
//! each source of the mount that writes back, via
//! [`AnySource::ingest`](stash_backend::AnySource::ingest).
//!
//! ## Shape
//!
//! Each session of a mount has one ordered log of records. Producers append to
//! it, and each consumer reads it from its own cursor. Producers and consumers
//! never wait for each other.
//!
//! ```text
//!   the queue actor, one task for each mount folder (QueueHandle starts it):
//!     turn-end hook ──▶ record_hook                 streams/<s>/transcript.json, when its source changes
//!        └─▶ read that transcript from its offset    streams/<s>/log/<seq>.json: the turns read
//!                                                    streams/<s>/notes.json: the count, with extraction
//!        └─▶ with `notes`: the due rule, and the request for the agent
//!     tool-end hook ──▶ count the new text           streams/<s>/notes.json, from its own offset
//!        └─▶ the due rule, and the request for the agent
//!     ingest request ──▶ append_ingest              one record: the batch
//!     every scan ──▶ read every open transcript; every minute ──▶ trim_sent_records
//!     detach ──▶ close_streams: one last read, then no read until the next hook
//!
//!   one task for each consumer ──▶ the next group of each stream, in turn
//!        │  group the records from its cursor   (its Consumer::grouping)
//!        │  save the range, then handle         (streams/<s>/cursors/<its cursor>.json)
//!        │       ├─ handled ─▶ move the cursor
//!        │       ├─ refused, or out of attempts ─▶ a writer: writers/<w>/terminal/; another: passed over
//!        │       └─ any other error ─▶ that stream waits, then the same group again
//! ```
//!
//! ## Modules
//!
//! | Module         | Holds |
//! |----------------|-------|
//! | [`queue`]      | the records, the per-session logs and cursors, the trim, the counts |
//! | [`consumer`]   | one consumer of the logs: its cursor, grouping, waiting, `terminal/` and `redrive/` |
//! | [`writer`]     | the consumer that writes back to a source: cutting into calls, and sending |
//! | [`tool_uses`]  | the consumer that hands each turn's tool calls to a handler |
//! | [`engine`]     | the queue actor of a mount, and the consumer tasks |
//! | `folder`       | the layout of the queue's folder, and its durable writes |
//! | [`capture`]    | the transcript producer, and one reader for each harness |
//! | [`ingest`]     | the ingest producer: the batch that a program sends, its checks, its append |
//! | [`notes`]      | the count of each session, and the rule that tells when a note is due |
//! | [`update`]     | the jobs of `stash update` on the writers: `dequeued/`, and the cursors of an added writer |

pub mod backoff;
pub mod capture;
pub mod clock;
pub mod consumer;
pub mod engine;
pub mod error;
mod folder;
pub mod harness;
pub mod ingest;
pub mod notes;
mod options;
pub mod queue;
pub mod tool_uses;
pub mod update;
pub mod writer;

pub use backoff::BackoffPolicy;
pub use clock::{SystemClock, WallClock};
pub use consumer::{Consumer, ConsumerInput, RedriveResult, redrive};
pub use engine::{QueueHandle, SyncEngine};
pub use error::{Result, SyncError};
pub use harness::Harness;
pub use ingest::{IngestBatch, IngestMessage};
pub use options::SyncOptions;
pub use queue::{ConsumerId, Queue, UnsentWrites};
pub use update::{
    KindWrites, dequeue_failed, dequeue_records, kind_writes, put_back_records, start_writer_at,
};
pub use writer::WriterInput;
