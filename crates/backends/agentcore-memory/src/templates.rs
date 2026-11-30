//! The templates of the AgentCore records whose text has a known shape: a body
//! and a preview for each shape.

use stash_backend::Templates;

use crate::model::{MemoryRecord, RecordType, StrategyType};

static EPISODE: Templates = Templates::new(
    include_str!("../templates/episode.md.j2"),
    include_str!("../templates/episode.preview.j2"),
);
static REFLECTION: Templates = Templates::new(
    include_str!("../templates/reflection.md.j2"),
    include_str!("../templates/reflection.preview.j2"),
);
static PREFERENCE: Templates = Templates::new(
    include_str!("../templates/preference.md.j2"),
    include_str!("../templates/preference.preview.j2"),
);
static SUMMARY: Templates = Templates::new(
    include_str!("../templates/summary.md.j2"),
    include_str!("../templates/summary.preview.j2"),
);
/// The templates of the shape of `record`. A custom override is laid out as
/// the strategy that it overrides. `None`, for a semantic record, a strategy
/// with no fixed output, or a record with no strategy type, is the default
/// memory layout: the text as it is, and the whole text as the preview.
pub(crate) fn of(record: &MemoryRecord) -> Option<&'static Templates> {
    use StrategyType::*;
    match record.strategy_type? {
        Episodic | CustomEpisodic if record.record_type == Some(RecordType::Reflection) => {
            Some(&REFLECTION)
        }
        Episodic | CustomEpisodic => Some(&EPISODE),
        UserPreference | CustomUserPreference => Some(&PREFERENCE),
        Summarization | CustomSummarization => Some(&SUMMARY),
        Semantic | CustomSemantic | Custom | CustomUserDefined | CustomSelfManaged => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MetadataBag, MetadataValue, RECORD_TYPE_KEY};
    use stash_backend::MemoryEntry;
    use stash_backend::testing::render;

    /// The text of the file of a record, before its metadata block, and its
    /// preview.
    fn file(strategy: Option<StrategyType>, metadata: MetadataBag, text: &str) -> (String, String) {
        let record = MemoryRecord {
            text: text.to_string(),
            strategy_type: strategy,
            record_type: RecordType::of(&metadata),
            metadata,
            ..MemoryRecord::new("record-1")
        };
        let entry = render(&MemoryEntry::from(record)).unwrap();
        let body = String::from_utf8(entry.content.unwrap().bytes.to_vec()).unwrap();
        let text = body
            .split_once("\n\n````yaml\n")
            .map_or(body.as_str(), |(text, _)| text)
            .to_string();
        (text, entry.preview.unwrap_or_default())
    }

    fn laid_out(strategy: StrategyType, text: &str) -> String {
        file(Some(strategy), MetadataBag::new(), text).0
    }

    fn reflection(text: &str) -> String {
        let metadata = MetadataBag::from([(
            RECORD_TYPE_KEY.to_string(),
            MetadataValue::Text("REFLECTION".to_string()),
        )]);
        file(Some(StrategyType::Episodic), metadata, text).0
    }

    #[test]
    fn an_episode_is_a_section_for_each_field_and_its_turns_are_left_out() {
        let episode = r#"{"situation":"The build failed.","intent":"To migrate.",
            "assessment":"SUCCESS","justification":"It built.","reflection":"",
            "turns":[{"situation":"a turn","action":"an action"}],"metadata":null}"#;
        let (text, preview) = file(Some(StrategyType::Episodic), MetadataBag::new(), episode);
        assert_eq!(
            text,
            "## Situation\n\nThe build failed.\n\n## Intent\n\nTo migrate.\n\n\
             ## Assessment\n\nSUCCESS\n\n## Justification\n\nIt built."
        );
        assert_eq!(preview, "To migrate.");
    }

    #[test]
    fn a_reflection_title_is_the_heading_of_the_file() {
        assert_eq!(
            reflection(
                r#"{"title":"Sequencing","use_cases":"Migrations","hints":"Build first.\nThen test.","confidence":"high"}"#
            ),
            "# Sequencing\n\n## Use cases\n\nMigrations\n\n## Hints\n\nBuild first.\nThen test.\n\n\
             ## Confidence\n\nhigh"
        );
        assert_eq!(reflection(r#"{"title":"  ","hints":"H"}"#), "## Hints\n\nH");
    }

    #[test]
    fn a_preference_is_sections_and_its_categories_bullets() {
        let preference =
            r#"{"context":"C","preference":"P","categories":["a","b"],"metadata":null}"#;
        assert_eq!(
            laid_out(StrategyType::UserPreference, preference),
            "## Context\n\nC\n\n## Preference\n\nP\n\n## Categories\n\n- a\n- b"
        );
        assert_eq!(
            laid_out(
                StrategyType::UserPreference,
                r#"{"preference":"P","categories":null}"#
            ),
            "## Preference\n\nP"
        );
        assert_eq!(
            laid_out(
                StrategyType::UserPreference,
                r#"{"preference":"P","categories":3}"#
            ),
            "## Preference\n\nP"
        );
        // Only an item that is text is a bullet, and each line of it stays in it.
        assert_eq!(
            laid_out(
                StrategyType::UserPreference,
                r#"{"preference":"P","categories":["", " ", null, {"k":"v"}, "one\n\ntwo"]}"#
            ),
            "## Preference\n\nP\n\n## Categories\n\n- one\n  \n  two"
        );
    }

    #[test]
    fn a_summary_is_a_section_for_each_topic_with_its_escapes_decoded() {
        let summary = "    <topic name=\"Build &amp; test\">\n        The &quot;POM&quot; was &lt;upgraded&gt;, it&#39;s done.\n    </topic>\n    <topic name=\"Next\">\n        Ship.\n    </topic>\n";
        assert_eq!(
            laid_out(StrategyType::Summarization, summary),
            "## Build & test\n\nThe \"POM\" was <upgraded>, it's done.\n\n## Next\n\nShip."
        );
        // `&amp;` is decoded last, so text that was `&lt;` before escaping stays `&lt;`.
        assert_eq!(
            laid_out(
                StrategyType::Summarization,
                "<topic name=\"A\">&amp;lt;</topic>\nB &amp; C"
            ),
            "## A\n\n&lt;\n\nB & C"
        );
    }

    #[test]
    fn the_text_between_topics_stays_and_a_topic_with_no_closing_tag_runs_to_the_end() {
        let summary = "<topic name=\"A\">\n    a\n</topic>\nA note.\n<topic name=\"B\">\n    b";
        assert_eq!(
            laid_out(StrategyType::Summarization, summary),
            "## A\n\na\n\nA note.\n\n## B\n\nb"
        );
        assert_eq!(
            laid_out(
                StrategyType::Summarization,
                "<topic name=\"A\">a</topic>\n<topic name=\"no end of the tag"
            ),
            "## A\n\na\n\n<topic name=\"no end of the tag"
        );
    }

    #[test]
    fn the_strategy_type_chooses_the_layout() {
        let json = r#"{"situation":"S","context":"C"}"#;
        let topics = "<topic name=\"T\">\nt\n</topic>";
        for strategy in [StrategyType::Episodic, StrategyType::CustomEpisodic] {
            assert_eq!(
                laid_out(strategy, json),
                "## Situation\n\nS",
                "{strategy:?}"
            );
        }
        for strategy in [
            StrategyType::UserPreference,
            StrategyType::CustomUserPreference,
        ] {
            assert_eq!(laid_out(strategy, json), "## Context\n\nC", "{strategy:?}");
        }
        for strategy in [
            StrategyType::Summarization,
            StrategyType::CustomSummarization,
        ] {
            assert_eq!(laid_out(strategy, topics), "## T\n\nt", "{strategy:?}");
        }
        for strategy in [
            StrategyType::Semantic,
            StrategyType::CustomSemantic,
            StrategyType::Custom,
            StrategyType::CustomUserDefined,
            StrategyType::CustomSelfManaged,
        ] {
            assert_eq!(laid_out(strategy, json), json, "{strategy:?}");
            assert_eq!(laid_out(strategy, topics), topics, "{strategy:?}");
        }
        let reflection_type = MetadataBag::from([(
            RECORD_TYPE_KEY.to_string(),
            MetadataValue::Text("REFLECTION".to_string()),
        )]);
        for strategy in [StrategyType::Episodic, StrategyType::CustomEpisodic] {
            assert_eq!(
                file(Some(strategy), reflection_type.clone(), r#"{"title":"T"}"#).0,
                "# T",
                "{strategy:?}"
            );
        }
        assert_eq!(file(None, MetadataBag::new(), json).0, json);
        assert_eq!(laid_out(StrategyType::Episodic, topics), topics);
        assert_eq!(laid_out(StrategyType::Summarization, json), json);
    }

    #[test]
    fn a_record_with_nothing_to_lay_out_stays_as_it_is() {
        // serde_json refuses JSON nested deeper than 128 levels.
        let too_deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        for text in [
            "A fact in prose.",
            "{not json",
            "42",
            "{}",
            r#"{"situation":"","intent":42}"#,
            r#"{"situation":"   ","title":"   ","context":"   "}"#,
            too_deep.as_str(),
        ] {
            assert_eq!(laid_out(StrategyType::Episodic, text), text);
            assert_eq!(reflection(text), text);
            assert_eq!(laid_out(StrategyType::UserPreference, text), text);
        }
        for text in ["Prose.", "Write <topic name=\"x\"> tags"] {
            assert_eq!(laid_out(StrategyType::Summarization, text), text);
        }
    }

    #[test]
    fn each_shape_ends_with_the_fetch_time_and_the_metadata_block_and_its_preview_leaves_them_out()
    {
        let metadata = |record_type: &str| {
            MetadataBag::from([(
                RECORD_TYPE_KEY.to_string(),
                MetadataValue::Text(record_type.to_string()),
            )])
        };
        for (strategy, record_type, text, laid_out, preview) in [
            (
                StrategyType::Episodic,
                "BASE",
                r#"{"situation":"S"}"#,
                "## Situation\n\nS",
                "## Situation\n\nS",
            ),
            (
                StrategyType::Episodic,
                "REFLECTION",
                r#"{"title":"T"}"#,
                "# T",
                "# T",
            ),
            (
                StrategyType::UserPreference,
                "BASE",
                r#"{"preference":"P"}"#,
                "## Preference\n\nP",
                "## Preference\n\nP",
            ),
            (
                StrategyType::Summarization,
                "BASE",
                "<topic name=\"N\">n</topic>",
                "## N\n\nn",
                "N: n",
            ),
            (StrategyType::Episodic, "BASE", "Prose.", "Prose.", "Prose."),
            (
                StrategyType::UserPreference,
                "BASE",
                "Prose.",
                "Prose.",
                "Prose.",
            ),
            (
                StrategyType::Summarization,
                "BASE",
                "Prose.",
                "Prose.",
                "Prose.",
            ),
        ] {
            let record = MemoryRecord {
                text: text.to_string(),
                strategy_type: Some(strategy),
                record_type: RecordType::of(&metadata(record_type)),
                metadata: metadata(record_type),
                ..MemoryRecord::new("record-1")
            };
            let entry = render(&MemoryEntry::from(record)).unwrap();
            let body = String::from_utf8(entry.content.unwrap().bytes.to_vec()).unwrap();
            assert_eq!(
                body,
                format!(
                    "{laid_out}\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n\
                     x-amz-agentcore-memory-recordType: {record_type}\n````\n"
                ),
                "{strategy:?} {record_type}"
            );
            assert_eq!(
                entry.preview.as_deref(),
                Some(preview),
                "{strategy:?} {record_type}"
            );
        }
        let without_metadata = MemoryRecord {
            text: r#"{"situation":"S"}"#.to_string(),
            strategy_type: Some(StrategyType::Episodic),
            ..MemoryRecord::new("record-1")
        };
        let entry = render(&MemoryEntry::from(without_metadata)).unwrap();
        assert_eq!(
            entry.content.unwrap().bytes.as_ref(),
            b"## Situation\n\nS\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n"
        );

        // A fence in the record's own text is part of the text.
        let fenced = "Run this:\n\n````yaml\nstep: build\n````";
        let record = MemoryRecord {
            text: fenced.to_string(),
            strategy_type: Some(StrategyType::CustomEpisodic),
            record_type: Some(RecordType::Base),
            metadata: metadata("BASE"),
            ..MemoryRecord::new("record-1")
        };
        let entry = render(&MemoryEntry::from(record)).unwrap();
        assert_eq!(entry.preview.as_deref(), Some(fenced));
    }

    fn preview(strategy: Option<StrategyType>, metadata: MetadataBag, text: &str) -> String {
        file(strategy, metadata, text).1
    }

    #[test]
    fn an_episode_previews_as_its_assessed_intent() {
        let episode = r#"{"situation":"S","intent":"To migrate.","turns":[]}"#;
        let assessed = MetadataBag::from([(
            "x-amz-agentcore-memory-episode-assessment".to_string(),
            MetadataValue::Text("SUCCESS".to_string()),
        )]);
        assert_eq!(
            preview(Some(StrategyType::Episodic), assessed, episode),
            "[SUCCESS] To migrate."
        );
        assert_eq!(
            preview(
                Some(StrategyType::CustomEpisodic),
                MetadataBag::new(),
                episode
            ),
            "To migrate."
        );
        // With no intent to show, the preview is the body.
        assert_eq!(
            preview(
                Some(StrategyType::Episodic),
                MetadataBag::new(),
                r#"{"situation":"S"}"#
            ),
            "## Situation\n\nS"
        );
    }

    #[test]
    fn a_preference_previews_without_its_categories() {
        assert_eq!(
            preview(
                Some(StrategyType::UserPreference),
                MetadataBag::new(),
                r#"{"context":"C","preference":"P","categories":["a","b"]}"#
            ),
            "## Context\n\nC\n\n## Preference\n\nP"
        );
    }

    #[test]
    fn a_summary_previews_as_one_line_for_each_topic() {
        let long = "word ".repeat(60);
        let summary = format!(
            "    <topic name=\"Build &amp; test\">\n        The &quot;POM&quot; was upgraded. Then the tests ran.\n    </topic>\n    <topic name=\"Long\">\n        {long}\n    </topic>\n"
        );
        assert_eq!(
            preview(
                Some(StrategyType::Summarization),
                MetadataBag::new(),
                &summary
            ),
            format!(
                "Build & test: The \"POM\" was upgraded.\nLong: {}…",
                "word ".repeat(40)
            )
        );
    }

    #[test]
    fn a_fact_a_reflection_and_a_record_of_no_known_shape_preview_as_their_whole_text() {
        let fact = "The user prefers dark mode.\nIn every editor.\nAt 14 points.\nAlways.";
        for strategy in [
            Some(StrategyType::Semantic),
            Some(StrategyType::CustomSemantic),
            Some(StrategyType::CustomSelfManaged),
            None,
        ] {
            assert_eq!(
                preview(strategy, MetadataBag::new(), fact),
                fact,
                "{strategy:?}"
            );
        }
        let reflection_type = MetadataBag::from([(
            RECORD_TYPE_KEY.to_string(),
            MetadataValue::Text("REFLECTION".to_string()),
        )]);
        assert_eq!(
            preview(
                Some(StrategyType::Episodic),
                reflection_type,
                r#"{"title":"T","use_cases":"U","hints":"H"}"#
            ),
            "# T\n\n## Use cases\n\nU\n\n## Hints\n\nH"
        );
    }
}
