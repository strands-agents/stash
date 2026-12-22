//! What a kind returns, and the facts that the framework needs to make a file
//! of it.

use std::fmt;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use minijinja::Environment;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use stash_path::{BackendDirPath, FileName};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::{BackendError, Result};

static SOURCE_ROOT: BackendDirPath = BackendDirPath::root();

/// A file that a source shows under its root. The source chooses the path.
#[derive(Clone, Debug, PartialEq)]
pub struct AdditionalFile {
    /// The path under the source root, such as `_tools/Search.json`.
    pub path: String,
    pub bytes: Vec<u8>,
}

/// How a record of a source becomes a file. Each record type names its own
/// templates, which read its serialized fields.
pub trait FileProjection: Fields + Send + Sync {
    /// The templates of this type's files, in a `static`.
    fn templates(&self) -> &'static Templates;
    /// The same for the same object in each call.
    fn id(&self) -> &str;
    /// The name of the record's file, for example `2026-10-14__deploy-runbook.md`.
    fn file_name(&self) -> Result<FileName>;
    /// The folder below the source root, for example a namespace.
    fn dir(&self) -> &BackendDirPath {
        &SOURCE_ROOT
    }
    fn created_at(&self) -> Option<Timestamp> {
        None
    }
    fn updated_at(&self) -> Option<Timestamp> {
        None
    }
    /// The `stash_key` of a record that is a copy of a Stash note.
    fn note_key(&self) -> Option<&str> {
        None
    }
    /// The file of the record: its body template rendered, or its bytes as
    /// they are. The preview template renders either way.
    fn body(&self) -> Body<'_> {
        Body::Template
    }
    /// How the mount keeps the file of the record: a record that a refresh
    /// fetches again, by default, or a snapshot that no refresh fetches.
    fn lifecycle(&self) -> RecordLifecycle {
        RecordLifecycle::Refreshed
    }
}

/// How the mount keeps the file of a record ([`FileProjection::lifecycle`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordLifecycle {
    /// A record of the source: a refresh fetches it again by its id.
    Refreshed,
    /// A one-time snapshot: no refresh fetches it again.
    Snapshot,
}

/// The serialized fields of a record, which its templates read. Each type
/// that implements `Serialize` has them, so a record derives `Serialize`.
pub trait Fields {
    fn fields(&self) -> minijinja::Value;
}

impl<T: Serialize> Fields for T {
    fn fields(&self) -> minijinja::Value {
        minijinja::Value::from(minijinja::value::Serde(self))
    }
}

/// Adds a kind's own filters to the environment of its templates.
pub type AddFilters = fn(&mut Environment<'static>);

/// The body and the preview of the files of one record type, as minijinja
/// templates.
/// What a record's file is ([`FileProjection::body`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body<'a> {
    /// The body template of the record's [`Templates`], rendered with its
    /// fields.
    Template,
    /// These bytes, as they are, also when they are not text. Its preview
    /// template renders with no `body`.
    Raw(&'a [u8]),
}

pub struct Templates {
    /// `None` for a record whose file is always [`Body::Raw`].
    pub(crate) body: Option<&'static str>,
    pub(crate) preview: &'static str,
    pub(crate) filters: Option<AddFilters>,
    pub(crate) parsed: OnceLock<Result<Environment<'static>, BackendError>>,
}

/// Two templates are the same when they are the same `static`.
impl PartialEq for Templates {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl fmt::Debug for Templates {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Templates")
            .field("body", &self.body)
            .field("preview", &self.preview)
            .finish_non_exhaustive()
    }
}

impl Templates {
    /// The first lines of the body.
    pub const PREVIEW_FROM_BODY: &'static str = "{{ body | preview }}";

    pub const fn new(body: &'static str, preview: &'static str) -> Self {
        Templates {
            body: Some(body),
            preview,
            filters: None,
            parsed: OnceLock::new(),
        }
    }

    /// Only a preview template, for a record whose file is always
    /// [`Body::Raw`], so it needs no body template.
    pub const fn preview_only(preview: &'static str) -> Self {
        Templates {
            body: None,
            preview,
            filters: None,
            parsed: OnceLock::new(),
        }
    }

    /// The same templates, which can also call the filters that `add` adds.
    /// Each `static` has its own environment, so no other kind sees them.
    pub const fn with_filters(mut self, add: AddFilters) -> Self {
        self.filters = Some(add);
        self
    }
}

/// A point in time. A template reads it as RFC 3339 text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Timestamp(pub SystemTime);

impl From<SystemTime> for Timestamp {
    fn from(at: SystemTime) -> Self {
        Timestamp(at)
    }
}

impl Timestamp {
    /// `None` for a time that a calendar date cannot hold.
    pub(crate) fn utc(self) -> Option<OffsetDateTime> {
        let seconds = match self.0.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()).ok()?,
            Err(before) => -i64::try_from(before.duration().as_secs()).ok()?,
        };
        OffsetDateTime::from_unix_timestamp(seconds).ok()
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = self
            .utc()
            .and_then(|at| at.format(&Rfc3339).ok())
            .ok_or_else(|| serde::ser::Error::custom("a time outside the calendar"))?;
        serializer.serialize_str(&text)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let at = OffsetDateTime::parse(&text, &Rfc3339).map_err(|error| {
            serde::de::Error::custom(format!("the time {text:?} is not RFC 3339: {error}"))
        })?;
        Ok(Timestamp(SystemTime::from(at)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_time_outside_the_calendar_fails_to_serialize_and_does_not_panic() {
        let far = Timestamp(UNIX_EPOCH + Duration::from_secs(1_000_000_000_000));
        assert_eq!(far.utc(), None);
        assert!(serde_json::to_string(&far).is_err());
        let ok = Timestamp(UNIX_EPOCH + Duration::from_secs(1_791_936_000));
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            "\"2026-10-14T00:00:00Z\""
        );
    }
}
