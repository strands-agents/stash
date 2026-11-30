//! Memory records in transport-neutral terms, and how each one becomes a
//! `MemoryEntry`.

use std::collections::BTreeMap;
use std::time::SystemTime;

pub use stash_backend::MetadataValue;
use stash_backend::{BackendDirPath, MemoryEntry, Timestamp};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::templates;

/// One memory record. Both transports return it.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct MemoryRecord {
    pub id: String,
    /// The one namespace this record is filed under, as a folder below the
    /// source root.
    pub namespace: BackendDirPath,
    pub text: String,
    pub metadata: MetadataBag,
    pub created_at: Option<Timestamp>,
    pub strategy_type: Option<StrategyType>,
    pub record_type: Option<RecordType>,
}

/// AgentCore's metadata key of the type of the strategy that made a record.
const STRATEGY_TYPE_KEY: &str = "x-amz-agentcore-memory-strategyType";

/// The type of the strategy that made a record, as the service names it in the
/// record's metadata. A custom strategy that overrides a built-in one is
/// `CUSTOM_` and the built-in name, for example `CUSTOM_EPISODIC`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StrategyType {
    Semantic,
    UserPreference,
    Episodic,
    Summarization,
    CustomSemantic,
    CustomUserPreference,
    CustomEpisodic,
    CustomSummarization,
    Custom,
    CustomUserDefined,
    CustomSelfManaged,
}

impl StrategyType {
    /// The type that `metadata` names. `None` for `NONE` (the record has no
    /// strategy), for no name, and for a name that this crate does not know.
    pub fn of(metadata: &MetadataBag) -> Option<Self> {
        let MetadataValue::Text(name) = metadata.get(STRATEGY_TYPE_KEY)? else {
            return None;
        };
        let strategy = match name.as_str() {
            "SEMANTIC" => StrategyType::Semantic,
            "USER_PREFERENCE" => StrategyType::UserPreference,
            "EPISODIC" => StrategyType::Episodic,
            "SUMMARIZATION" => StrategyType::Summarization,
            "CUSTOM_SEMANTIC" => StrategyType::CustomSemantic,
            "CUSTOM_USER_PREFERENCE" => StrategyType::CustomUserPreference,
            "CUSTOM_EPISODIC" => StrategyType::CustomEpisodic,
            "CUSTOM_SUMMARIZATION" => StrategyType::CustomSummarization,
            "CUSTOM" => StrategyType::Custom,
            "CUSTOM_USER_DEFINED" => StrategyType::CustomUserDefined,
            "CUSTOM_SELF_MANAGED" => StrategyType::CustomSelfManaged,
            _ => return None,
        };
        Some(strategy)
    }
}

/// AgentCore's metadata key of the type of a record.
pub(crate) const RECORD_TYPE_KEY: &str = "x-amz-agentcore-memory-recordType";

/// The type of a record, as the service names it in the record's metadata. An
/// episodic strategy makes episodes (`BASE`), and the reflections that it
/// distills from them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecordType {
    Base,
    Reflection,
}

impl RecordType {
    /// The type that `metadata` names. `None` for no name, and for a name that
    /// this crate does not know.
    pub fn of(metadata: &MetadataBag) -> Option<Self> {
        let MetadataValue::Text(name) = metadata.get(RECORD_TYPE_KEY)? else {
            return None;
        };
        match name.as_str() {
            "BASE" => Some(RecordType::Base),
            "REFLECTION" => Some(RecordType::Reflection),
            _ => None,
        }
    }
}

/// A record whose id has words is named by its id, and any other by its text.
/// The templates follow the shape of the record's strategy ([`templates::of`]).
impl From<MemoryRecord> for MemoryEntry {
    fn from(record: MemoryRecord) -> Self {
        let updated_at = updated_at(&record.metadata);
        let title = record
            .id
            .strip_prefix("mem-")
            .filter(|_| is_meaningful_id(&record.id))
            .map(str::to_string);
        MemoryEntry {
            templates: templates::of(&record),
            id: record.id,
            path: record.namespace,
            title,
            text: record.text,
            created_at: record.created_at,
            updated_at,
            metadata: record.metadata,
            tier: None,
            terms: None,
        }
    }
}

fn updated_at(metadata: &MetadataBag) -> Option<Timestamp> {
    match metadata.get(UPDATED_AT_KEY)? {
        MetadataValue::DateTime(at) => Some(Timestamp(*at)),
        MetadataValue::Text(at) => parse_utc_timestamp(at).map(Timestamp),
        _ => None,
    }
}

/// A `mem-` id with at least 20 more characters that are not a UUID.
fn is_meaningful_id(id: &str) -> bool {
    let Some(remainder) = id.strip_prefix("mem-") else {
        return false;
    };
    if remainder.len() < 20 {
        return false;
    }
    let parts = remainder.split('-').collect::<Vec<_>>();
    let uuid_lengths = [8, 4, 4, 4, 12];
    let is_uuid = parts.len() == uuid_lengths.len()
        && parts
            .iter()
            .zip(uuid_lengths)
            .all(|(part, len)| part.len() == len && part.chars().all(|ch| ch.is_ascii_hexdigit()));
    !is_uuid
}

impl MemoryRecord {
    pub fn new(id: impl Into<String>) -> Self {
        MemoryRecord {
            id: id.into(),
            ..MemoryRecord::default()
        }
    }
}

fn parse_utc_timestamp(text: &str) -> Option<SystemTime> {
    if !text.ends_with('Z') {
        return None;
    }
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(SystemTime::from)
}

pub type MetadataBag = BTreeMap<String, MetadataValue>;

pub(crate) const UPDATED_AT_KEY: &str = "x-amz-agentcore-memory-updatedAt";

#[cfg(test)]
mod tests {
    use super::*;
    use stash_backend::from_epoch_secs;

    fn stamped(value: MetadataValue) -> MemoryRecord {
        MemoryRecord {
            metadata: BTreeMap::from([(UPDATED_AT_KEY.to_string(), value)]),
            ..MemoryRecord::new("record-1")
        }
    }

    #[test]
    fn a_stamped_update_time_is_read_from_the_metadata_bag() {
        let at = from_epoch_secs(1_700_000_000.0);
        assert_eq!(
            MemoryEntry::from(stamped(MetadataValue::DateTime(at))).updated_at,
            Some(Timestamp(at))
        );
    }

    #[test]
    fn an_iso_8601_string_counts_as_the_same_instant() {
        // The bag is loosely typed: a timestamp may arrive modeled or spelled.
        let record = stamped(MetadataValue::Text("2023-11-14T22:13:20Z".to_string()));
        assert_eq!(
            MemoryEntry::from(record).updated_at,
            Some(Timestamp(from_epoch_secs(1_700_000_000.0)))
        );
    }

    #[test]
    fn no_answer_is_none_rather_than_an_invented_time() {
        // Absent bag, absent key, and a value that is not a timestamp all mean
        // "the service did not say", never the epoch and never `created_at`.
        assert_eq!(
            MemoryEntry::from(MemoryRecord::new("record-1")).updated_at,
            None
        );
        assert_eq!(
            MemoryEntry::from(MemoryRecord {
                metadata: BTreeMap::from([(
                    "some-other-key".to_string(),
                    MetadataValue::DateTime(from_epoch_secs(1.0)),
                )]),
                ..MemoryRecord::new("record-1")
            })
            .updated_at,
            None
        );
        for wrong in [
            MetadataValue::Number(1_700_000_000.0),
            MetadataValue::Text("not a date".to_string()),
            MetadataValue::TextList(vec!["2023-11-14T22:13:20Z".to_string()]),
            MetadataValue::Unknown,
            // A numeric offset is the one spelling deliberately *not* read; see
            // `parse_utc_timestamp`.
            MetadataValue::Text("2023-11-14T17:13:20-05:00".to_string()),
        ] {
            assert_eq!(
                MemoryEntry::from(stamped(wrong.clone())).updated_at,
                None,
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn the_strategy_type_is_read_from_the_metadata_by_the_name_the_service_gives() {
        let named = |value: MetadataValue| {
            StrategyType::of(&BTreeMap::from([(STRATEGY_TYPE_KEY.to_string(), value)]))
        };
        let text = |name: &str| named(MetadataValue::Text(name.to_string()));
        for (name, strategy) in [
            ("SEMANTIC", StrategyType::Semantic),
            ("USER_PREFERENCE", StrategyType::UserPreference),
            ("EPISODIC", StrategyType::Episodic),
            ("SUMMARIZATION", StrategyType::Summarization),
            ("CUSTOM_SEMANTIC", StrategyType::CustomSemantic),
            ("CUSTOM_USER_PREFERENCE", StrategyType::CustomUserPreference),
            ("CUSTOM_EPISODIC", StrategyType::CustomEpisodic),
            ("CUSTOM_SUMMARIZATION", StrategyType::CustomSummarization),
            ("CUSTOM", StrategyType::Custom),
            ("CUSTOM_USER_DEFINED", StrategyType::CustomUserDefined),
            ("CUSTOM_SELF_MANAGED", StrategyType::CustomSelfManaged),
        ] {
            assert_eq!(text(name), Some(strategy), "{name}");
        }
        assert_eq!(text("NONE"), None);
        assert_eq!(text("semantic"), None);
        assert_eq!(named(MetadataValue::Number(1.0)), None);
        assert_eq!(StrategyType::of(&MetadataBag::new()), None);
    }

    #[test]
    fn the_record_type_is_read_from_the_metadata_by_the_name_the_service_gives() {
        let named = |value: MetadataValue| {
            RecordType::of(&BTreeMap::from([(RECORD_TYPE_KEY.to_string(), value)]))
        };
        let text = |name: &str| named(MetadataValue::Text(name.to_string()));
        assert_eq!(text("BASE"), Some(RecordType::Base));
        assert_eq!(text("REFLECTION"), Some(RecordType::Reflection));
        assert_eq!(text("reflection"), None);
        assert_eq!(named(MetadataValue::Number(1.0)), None);
        assert_eq!(RecordType::of(&MetadataBag::new()), None);
    }
}
