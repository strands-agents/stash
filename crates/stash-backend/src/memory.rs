//! The record that each memory kind returns, and the default layout of its
//! file.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde::{Serialize, Serializer};
use stash_path::{BackendDirPath, FileName};

use crate::error::Result;
use crate::excerpt::QueryTerms;
use crate::file_projection::{FileProjection, Templates, Timestamp};
use crate::render::dated_name;
use crate::tier::Tier;

/// The metadata key of a record that is a copy of a Stash note. Its value is
/// [`NoteCopy::key`](crate::NoteCopy::key).
pub const NOTE_KEY: &str = "stash_key";

/// One memory, from any memory kind. Its file is `<path>/<date>__<slug>.md`.
/// By default the file is the text, then the metadata in a YAML block.
#[derive(Clone, PartialEq, Debug, Default, Serialize)]
pub struct MemoryEntry {
    pub id: String,
    /// The folder below the source root, for example `actor/alice`.
    #[serde(skip)]
    pub path: BackendDirPath,
    /// The words that name the file, when the kind has better ones than the
    /// text. `None` names the file by the text.
    #[serde(skip)]
    pub title: Option<String>,
    pub text: String,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
    /// What else the kind keeps, by the kind's own keys.
    pub metadata: BTreeMap<String, MetadataValue>,
    /// The tier of the rank of a search hit. `None` outside a search.
    pub tier: Option<Tier>,
    /// The query terms and their IDF over the texts of all hits of the
    /// search. `None` outside a search.
    pub terms: Option<QueryTerms>,
    /// The templates of a kind that lays out its own text. They replace the
    /// default layout completely: the body, its metadata block, and the
    /// preview. `None` is the default layout.
    #[serde(skip)]
    pub templates: Option<&'static Templates>,
}

/// One value of a memory's metadata.
#[derive(Clone, PartialEq, Debug)]
pub enum MetadataValue {
    DateTime(SystemTime),
    Number(f64),
    Text(String),
    TextList(Vec<String>),
    Unknown,
}

/// The metadata block's form of each value: a time as RFC 3339, and a value of a
/// type that the kind does not know as `<unknown>`.
impl Serialize for MetadataValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            MetadataValue::DateTime(at) => Timestamp(*at).serialize(serializer),
            MetadataValue::Number(n) => serializer.serialize_f64(*n),
            MetadataValue::Text(text) => serializer.serialize_str(text),
            MetadataValue::TextList(texts) => texts.serialize(serializer),
            MetadataValue::Unknown => serializer.serialize_str("<unknown>"),
        }
    }
}

/// The text, then the time of the fetch and the metadata in a fenced YAML
/// block. The preview is the whole text.
pub(crate) static MEMORY_ENTRY: Templates = Templates::new(
    include_str!("../templates/memory/body.md.j2"),
    include_str!("../templates/memory/preview.j2"),
);

/// The default body, and a preview that is an excerpt of a search hit.
static NOTE: Templates = Templates::new(
    include_str!("../templates/memory/body.md.j2"),
    include_str!("../templates/memory/note.preview.j2"),
);

impl FileProjection for MemoryEntry {
    fn templates(&self) -> &'static Templates {
        match self.templates {
            Some(templates) => templates,
            None if self.note_key().is_some() => &NOTE,
            None => &MEMORY_ENTRY,
        }
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn file_name(&self) -> Result<FileName> {
        dated_name(self.created_at, self.title.as_deref().unwrap_or(&self.text))
    }

    fn dir(&self) -> &BackendDirPath {
        &self.path
    }

    fn created_at(&self) -> Option<Timestamp> {
        self.created_at
    }

    fn updated_at(&self) -> Option<Timestamp> {
        self.updated_at
    }

    fn note_key(&self) -> Option<&str> {
        match self.metadata.get(NOTE_KEY)? {
            MetadataValue::Text(key) => Some(key),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::from_epoch_secs;
    use crate::excerpt::excerpt;

    fn memory(text: &str) -> MemoryEntry {
        MemoryEntry {
            id: "mem-1".to_string(),
            path: BackendDirPath::parse("actor/alice").unwrap(),
            text: text.to_string(),
            created_at: Some(Timestamp(from_epoch_secs(1_791_936_000.0))),
            ..MemoryEntry::default()
        }
    }

    #[test]
    fn a_memory_is_a_file_in_its_folder_named_by_its_date_and_its_text() {
        let entry = crate::testing::render(&memory("Deploys freeze on Fridays")).unwrap();
        assert_eq!(
            entry.path.to_string(),
            "actor/alice/2026-10-14__deploys-freeze-on-fridays.md"
        );
    }

    #[test]
    fn a_title_names_the_file_in_place_of_the_text() {
        let titled = MemoryEntry {
            title: Some("deployment policy".to_string()),
            ..memory("Deploys freeze on Fridays")
        };
        assert_eq!(
            crate::testing::render(&titled).unwrap().path.to_string(),
            "actor/alice/2026-10-14__deployment-policy.md"
        );
    }

    #[test]
    fn the_body_is_the_text_then_the_fetch_time_and_the_metadata_as_yaml_and_the_preview_skips_them()
     {
        let with_metadata = MemoryEntry {
            metadata: BTreeMap::from([
                (
                    "strategy".to_string(),
                    MetadataValue::Text("semantic".to_string()),
                ),
                (
                    "seen".to_string(),
                    MetadataValue::DateTime(from_epoch_secs(1_791_936_000.0)),
                ),
                ("odd".to_string(), MetadataValue::Unknown),
            ]),
            ..memory("Deploys freeze on Fridays")
        };
        let entry = crate::testing::render(&with_metadata).unwrap();
        assert_eq!(
            String::from_utf8(entry.content.unwrap().bytes.to_vec()).unwrap(),
            "Deploys freeze on Fridays\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\nodd: <unknown>\n\
             seen: \"2026-10-14T00:00:00Z\"\nstrategy: semantic\n````\n"
        );
        assert_eq!(entry.preview.as_deref(), Some("Deploys freeze on Fridays"));

        let plain = crate::testing::render(&memory("Deploys freeze on Fridays")).unwrap();
        assert_eq!(
            plain.content.unwrap().bytes.as_ref(),
            b"Deploys freeze on Fridays\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n"
        );
    }

    #[test]
    fn a_fetch_time_in_the_metadata_of_the_record_is_the_one_in_the_block() {
        let own = MemoryEntry {
            metadata: BTreeMap::from([(
                "stash-fetched-at".to_string(),
                MetadataValue::Text("its own".to_string()),
            )]),
            ..memory("a fact")
        };
        let entry = crate::testing::render(&own).unwrap();
        assert_eq!(
            entry.content.unwrap().bytes.as_ref(),
            b"a fact\n\n````yaml\nstash-fetched-at: its own\n````\n"
        );
    }

    #[test]
    fn a_record_with_a_stash_key_gives_its_entry_that_key() {
        let copy = |key: MetadataValue| MemoryEntry {
            metadata: BTreeMap::from([(NOTE_KEY.to_string(), key)]),
            ..memory("# Build steps")
        };
        let key =
            crate::testing::render(&copy(MetadataValue::Text("s1:build-steps".into()))).unwrap();
        assert_eq!(key.key.as_deref(), Some("s1:build-steps"));

        let not_text = crate::testing::render(&copy(MetadataValue::Number(1.0))).unwrap();
        assert_eq!(not_text.key, None);
        assert_eq!(crate::testing::render(&memory("a fact")).unwrap().key, None);
    }

    #[test]
    fn a_note_hit_previews_an_excerpt_in_the_budget_of_its_tier_and_keeps_its_body() {
        let text = format!(
            "# Build steps\n\n## Key facts\n{}- Release builds sign the zebra artifact.\n",
            "- The build runs in the default container.\n".repeat(40)
        );
        let terms = QueryTerms::new("zebra artifact", &[&text]);
        let note = |tier: Option<Tier>| MemoryEntry {
            metadata: BTreeMap::from([(
                NOTE_KEY.to_string(),
                MetadataValue::Text("s1:build-steps".into()),
            )]),
            tier,
            terms: tier.map(|_| terms.clone()),
            ..memory(&text)
        };
        let listed = crate::testing::render(&note(None)).unwrap();
        assert_eq!(listed.preview.as_deref(), Some(text.as_str()));

        for (tier, budget) in [(Tier::Top, 1200), (Tier::Middle, 150), (Tier::Low, 100)] {
            let hit = crate::testing::render(&note(Some(tier))).unwrap();
            assert_eq!(
                hit.preview.unwrap(),
                excerpt(&terms, &text, budget),
                "{tier:?}"
            );
            assert_eq!(
                hit.content.unwrap().bytes,
                listed.content.as_ref().unwrap().bytes,
                "the body does not read the tier"
            );
        }
    }

    #[test]
    fn the_default_preview_is_the_whole_text() {
        let text = "Deploys freeze on Fridays.\nHotfixes need a second approver.\n\n\
                    The freeze starts at noon.\nIt ends on Monday.";
        let entry = crate::testing::render(&memory(text)).unwrap();
        assert_eq!(entry.preview.as_deref(), Some(text));
    }

    static SHAPED: Templates = Templates::new("## {{ text }}", "shaped: {{ text }}");

    #[test]
    fn a_kind_that_gives_its_own_templates_replaces_the_body_and_the_preview() {
        let shaped = MemoryEntry {
            templates: Some(&SHAPED),
            metadata: BTreeMap::from([(
                "strategy".to_string(),
                MetadataValue::Text("episodic".to_string()),
            )]),
            ..memory("Deploys")
        };
        let entry = crate::testing::render(&shaped).unwrap();
        assert_eq!(entry.content.unwrap().bytes.as_ref(), b"## Deploys");
        assert_eq!(entry.preview.as_deref(), Some("shaped: Deploys"));
    }
}
