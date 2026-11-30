//! The config as the daemon runs it: [`MountConfig`], built from
//! the typed tables that serde reads, with each source checked by its kind.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use stash_path::PathSegment;

use crate::error::Result;
use crate::parse::Document;
use crate::sources::{AnySourceConfig, UncheckedSource};
use crate::types::telemetry::{Signal, TelemetryExport};
use crate::types::validate::{self, mount_point_problem};
use crate::{ConfigError, LocalConfig, defaults};

/// The keys that every source has, whatever its kind.
pub const COMMON_KEYS: [&str; 3] = [
    "description",
    "expiry_interval_seconds",
    "refresh_interval_seconds",
];

/// A validated mount config: the document, with each source read by
/// its kind.
#[derive(Debug, Clone, PartialEq)]
pub struct MountConfig {
    pub mount_point: PathBuf,

    /// Each source, in the order of the file. Each name is unique, because
    /// TOML refuses a key that is written two times.
    pub sources: Vec<SourceEntry>,

    /// The most bytes that the cache holds.
    pub cache_max_bytes: u64,
    /// Seconds after a fetch when a record is fetched again, when its source
    /// sets no interval. 0 never fetches it again.
    pub refresh_interval_seconds: u64,
    /// Seconds after its last write or read when a file leaves the mount,
    /// when its source sets no interval. 0 keeps each file.
    pub expiry_interval_seconds: u64,

    /// The harnesses to install, in config order, each one time. Empty when no
    /// harness is configured. Names only: each harness chooses where its files
    /// go, and `attach DIR` or `--global` chooses which place, so a path here
    /// could only contradict them.
    pub harnesses: Vec<stash_sync::Harness>,

    /// `[extraction]`. Read it only through [`extracts`](Self::extracts).
    pub(crate) extraction: Extraction,

    /// The local store, which each mount has. The config has no key for it.
    pub local: LocalConfig,

    /// The collector of `[telemetry.export]`, when the config names one.
    pub telemetry_export: Option<TelemetryExport>,
}

/// One source as a validated config holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceEntry {
    /// The table key, and the folder below the mount point.
    pub name: PathSegment,
    /// The whole table, read by its kind.
    pub config: AnySourceConfig,
}

impl MountConfig {
    /// Each source whose config writes `kind` back, in source order.
    pub fn writers(&self, kind: stash_backend::WriteBack) -> impl Iterator<Item = &SourceEntry> {
        self.sources
            .iter()
            .filter(move |source| source.config.writes(kind))
    }

    /// Each source whose config writes any kind back, in source order.
    pub fn writes_back(&self) -> impl Iterator<Item = &SourceEntry> {
        self.sources.iter().filter(|source| {
            stash_backend::WriteBack::ALL
                .into_iter()
                .any(|kind| source.config.writes(kind))
        })
    }

    /// Whether the hooks of each harness of the mount ask the agent for
    /// notes.
    pub fn extracts(&self) -> bool {
        self.extraction.enabled
    }
}

/// The `[extraction]` table: the note requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Extraction {
    /// The hooks of each harness of the mount ask the agent for a note when
    /// one is due.
    #[serde(default)]
    pub enabled: bool,
}

/// Check `document` and resolve it into the [`MountConfig`] the daemon runs.
/// `mount_point`, when the caller gives one, is used as given in place of the
/// authored one, which is then not checked. Fails with every problem found.
pub(crate) fn build(
    document: Document,
    found: Vec<UncheckedSource>,
    mount_point: Option<PathBuf>,
) -> Result<MountConfig> {
    let mut problems: Vec<String> = match mount_point {
        None => mount_point_problem(&document).into_iter().collect(),
        Some(_) => Vec::new(),
    };
    problems.extend(validate::problems(&document, &found));
    if !problems.is_empty() {
        return Err(ConfigError::Validation(problems));
    }
    let mount_point = mount_point
        .or_else(|| document.mount_point.map(PathBuf::from))
        .ok_or_else(|| ConfigError::validation("Required field missing: mount_point"))?;
    let sources = found
        .into_iter()
        .map(|UncheckedSource { name, config, .. }| {
            let name = PathSegment::new(name.as_str()).map_err(|error| {
                ConfigError::validation(format!("{name:?} is not a valid mount name: {error}"))
            })?;
            Ok(SourceEntry { name, config })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(MountConfig {
        cache_max_bytes: document
            .cache_max_bytes
            .unwrap_or(defaults::CACHE_MAX_BYTES),
        refresh_interval_seconds: document
            .refresh_interval_seconds
            .unwrap_or(defaults::REFRESH_INTERVAL_SECONDS),
        expiry_interval_seconds: document
            .expiry_interval_seconds
            .unwrap_or(defaults::EXPIRY_INTERVAL_SECONDS),
        harnesses: document.harnesses,
        extraction: document.extraction.unwrap_or_default(),
        local: LocalConfig::default(),
        telemetry_export: document.telemetry.export.map(telemetry_export),
        mount_point,
        sources,
    })
}

/// The collector of `export`, with every default applied.
fn telemetry_export(export: crate::ExportBlock) -> TelemetryExport {
    let signals = export
        .signals
        .unwrap_or(vec![Signal::Metrics, Signal::Traces]);
    TelemetryExport {
        endpoint: export.endpoint,
        timeout_seconds: export
            .timeout_seconds
            .unwrap_or(defaults::TELEMETRY_TIMEOUT_SECONDS),
        auth: export.auth,
        metrics: signals.contains(&Signal::Metrics),
        traces: signals.contains(&Signal::Traces),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{CliOverrides, load_config_str};
    use crate::sources::AnySourceConfig;
    use crate::test_support::{
        MEMORY_ARN, minimal_config, validation_message, validation_messages,
    };
    use std::path::Path;

    fn load(document: &str) -> Result<MountConfig> {
        load_config_str(document, &CliOverrides::default())
    }

    fn refused(document: &str) -> String {
        validation_message(load(document).unwrap_err())
    }

    /// The error of a document that serde refuses, with its line and column.
    fn unread(document: &str) -> String {
        let error = load(document).unwrap_err();
        assert!(matches!(error, ConfigError::Toml(_)), "{error}");
        error.to_string()
    }

    const GATEWAY_URL: &str = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp";

    const ARCHIVE_ARN: &str =
        "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/archive-abcdefghij";

    /// Two memory sources, one of them a writer, and a web search between them.
    fn two_kinds() -> String {
        format!(
            r#"version = 1
mount_point = "/tmp/stash"

[sources.team]
kind = "agentcore-memory"
description = "Team notes"
refresh_interval_seconds = 45
arn = "{MEMORY_ARN}"
auth = {{ sigv4 = {{}} }}
write.trajectory.actor = "alice"

[sources.search]
kind = "gateway.web-search"
gateway_url = "{GATEWAY_URL}"
target = "web-search-tool"

[sources.archive]
kind = "agentcore-memory"
auth = {{ sigv4 = {{}} }}
arn = "{ARCHIVE_ARN}"
"#
        )
    }

    #[test]
    fn each_source_reads_by_its_kind_with_its_name_and_the_common_keys_in_file_order() {
        let config = load(&two_kinds()).unwrap();
        let read: Vec<(&str, &str, Option<u64>, &str)> = config
            .sources
            .iter()
            .map(|source| {
                (
                    source.name.as_str(),
                    source.config.description(),
                    source.config.refresh_interval_seconds(),
                    source.config.kind(),
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                ("team", "Team notes", Some(45), "agentcore-memory"),
                ("search", "", None, "gateway.web-search"),
                ("archive", "", None, "agentcore-memory"),
            ],
            "in the order of the file"
        );
        let memories: Vec<&str> = config
            .sources
            .iter()
            .filter_map(|source| match &source.config {
                AnySourceConfig::AgentCoreMemory(memory) => Some(memory.arn.memory_id()),
                _ => None,
            })
            .collect();
        assert_eq!(
            memories,
            ["mymem-abcdefghij", "archive-abcdefghij"],
            "each source reads its own keys"
        );
        let writers: Vec<&str> = config
            .writers(stash_backend::WriteBack::Trajectory)
            .map(|source| source.name.as_str())
            .collect();
        assert_eq!(writers, ["team"]);
    }

    #[test]
    fn an_unknown_or_missing_kind_is_refused_at_the_line_of_its_table() {
        let error = refused(&minimal_config(&format!(
            "[sources.x]\nkind = \"agentcore-memry\"\narn = {MEMORY_ARN:?}"
        )));
        assert!(
            error.starts_with("line 3, sources.x.kind: unknown variant `agentcore-memry`"),
            "{error}"
        );
        assert!(
            error.ends_with("Did you mean `agentcore-memory`?"),
            "{error}"
        );

        let gateway = refused(&minimal_config(&format!(
            "[sources.x]\nkind = \"gateway.web-serch\"\ngateway_url = {GATEWAY_URL:?}\ntarget = \"t\""
        )));
        assert!(
            gateway.ends_with("Did you mean `gateway.web-search`?"),
            "{gateway}"
        );

        let missing = refused(&minimal_config(&format!(
            "[sources.x]\narn = {MEMORY_ARN:?}"
        )));
        assert_eq!(missing, "line 3, sources.x: missing field `kind`");
    }

    #[test]
    fn a_gateway_source_whose_url_has_no_path_is_refused_with_the_url_to_use() {
        let host = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com";
        let error = refused(&minimal_config(&format!(
            "[sources.web]\nkind = \"gateway.web-search\"\ngateway_url = \"{host}\"\ntarget = \"t\""
        )));
        assert!(error.starts_with("sources.web: gateway_url "), "{error}");
        assert!(error.contains(&format!("use \"{host}/mcp\"")), "{error}");
    }

    #[test]
    fn a_list_of_sources_is_refused_at_its_line() {
        let error =
            unread("version = 1\nmount_point = \"/tmp/x\"\n[[sources]]\ntype = \"memory\"\n");
        assert!(error.contains("invalid type"), "{error}");
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn an_unknown_key_names_the_closest_known_one_and_a_bad_value_names_its_table_line_and_path() {
        let typo = refused(&format!(
            "version = 1\nmount_point = \"/tmp/x\"\n[sources.team]\nkind = \"agentcore-memory\"\n\
             arm = {MEMORY_ARN:?}\n"
        ));
        assert!(
            typo.starts_with("line 3, sources.team.arm: unknown field `arm`"),
            "{typo}"
        );
        assert!(typo.ends_with("Did you mean `arn`?"), "{typo}");

        let zero = refused(&format!(
            "{}prefetch = [{{ from = \"/*\", limit = 0 }}]\n",
            minimal_config("")
        ));
        assert!(
            zero.starts_with("line 5, sources.team.prefetch[0].limit: "),
            "{zero}"
        );
        assert!(zero.contains("nonzero"), "{zero}");
    }

    #[test]
    fn two_sources_with_one_name_are_refused_at_the_second_table_also_of_two_kinds() {
        let error = unread(&minimal_config(&format!(
            "[sources.team]\nkind = \"gateway.web-search\"\ngateway_url = {GATEWAY_URL:?}\ntarget = \"t\""
        )));
        assert!(error.contains("line 8"), "{error}");
    }

    #[test]
    fn each_source_with_a_write_table_writes_back_and_a_kind_without_one_refuses_it() {
        let archive = format!("arn = \"{ARCHIVE_ARN}\"");
        let two_writers = two_kinds().replace(
            &archive,
            &format!("{archive}\nwrite.trajectory.actor = \"bob\""),
        );
        let config = load(&two_writers).unwrap();
        let writers: Vec<&str> = config
            .writers(stash_backend::WriteBack::Trajectory)
            .map(|source| source.name.as_str())
            .collect();
        assert_eq!(writers, ["team", "archive"]);

        let web = refused(&two_kinds().replace(
            "target = \"web-search-tool\"",
            "target = \"web-search-tool\"\nwrite.trajectory.actor = \"alice\"",
        ));
        assert!(web.contains("unknown field `write`"), "{web}");
    }

    #[test]
    fn a_bearer_table_takes_exactly_one_of_env_and_file() {
        let endpoint = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/memory";
        let bearer = |keys: &str| {
            refused(&format!(
                "{}endpoint = {endpoint:?}\nauth = {{ bearer = {{ {keys} }} }}\n",
                minimal_config("").replace(crate::test_support::SIGNED, "")
            ))
        };
        let none = bearer("");
        assert!(none.contains("missing field `env` or `file`"), "{none}");
        let both = bearer("env = \"T\", file = \"/run/t\"");
        assert!(both.contains("env"), "{both}");
    }

    #[test]
    fn a_config_holds_up_to_twenty_five_sources() {
        let sources = |count: usize| {
            let tables: String = (0..count)
                .map(|i| {
                    format!("[sources.n{i}]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\nauth = {{ sigv4 = {{}} }}\n")
                })
                .collect();
            format!("version = 1\nmount_point = \"/tmp/stash\"\n\n{tables}")
        };
        assert!(load(&sources(crate::MAX_SOURCES)).is_ok());
        assert!(refused(&sources(crate::MAX_SOURCES + 1)).contains("at most 25"));
    }

    #[test]
    fn a_config_with_a_local_table_gets_the_unknown_key_error() {
        for (table, error) in [
            ("[local]\n", "unknown field `local`"),
            (
                "[local]\ndescription = \"notes\"\n",
                "unknown field `local`",
            ),
            (
                "[sources.notes]\nkind = \"local\"\n",
                "unknown variant `local`",
            ),
        ] {
            let text = format!("version = 1\nmount_point = \"/tmp/stash\"\n\n{table}");
            let message = load(&text).unwrap_err().to_string();
            assert!(message.contains(error), "{table}: {message}");
            assert!(message.contains("line 4"), "{table}: {message}");
            assert!(
                message.ends_with(
                    "`local` takes no config: each mount has the local store, \
                     at `local/` in the mount. Remove it."
                ),
                "{table}: {message}"
            );
        }
    }

    #[test]
    fn a_source_named_local_is_refused() {
        let named_local = minimal_config("").replace("[sources.team]", "[sources.local]");

        assert_eq!(
            refused(&named_local),
            "sources.local has the name of the local store; \
             give the source another name"
        );
    }

    /// An interval that the monotonic clock cannot add to now: a value that serde
    /// reads and that validation refuses.
    const TOO_LONG: &str = "refresh_interval_seconds = 9223372036854775807";

    /// The problem of [`TOO_LONG`] at `at`.
    fn too_long(at: &str) -> String {
        format!("{at} is too large for this platform's monotonic clock: 9223372036854775807")
    }

    #[test]
    fn a_config_with_no_sources_gets_the_local_store() {
        let config = load("version = 1\nmount_point = \"/tmp/stash\"\n").unwrap();

        assert_eq!(config.local, LocalConfig::default());
        assert!(config.sources.is_empty());
        assert_eq!(
            config.writers(stash_backend::WriteBack::Trajectory).count(),
            0
        );
    }

    #[test]
    fn extraction_is_off_unless_its_table_turns_it_on() {
        for (extraction, on) in [
            ("", false),
            ("extraction = {}", false),
            ("extraction = { enabled = false }", false),
            ("extraction = { enabled = true }", true),
        ] {
            let config = load(&minimal_config(extraction)).unwrap();
            assert_eq!(config.extracts(), on, "{extraction:?}");
        }
    }

    #[test]
    fn a_key_or_a_value_that_extraction_does_not_have_is_refused() {
        for (extraction, expected) in [
            (
                "[extraction]\nharnesses = [\"claude\"]",
                "unknown field `harnesses`, expected `enabled`",
            ),
            (
                "extraction = true",
                "invalid type: boolean `true`, expected struct Extraction",
            ),
            (
                "extraction = { enabled = \"yes\" }",
                "invalid type: string \"yes\", expected a boolean",
            ),
        ] {
            let error = unread(&minimal_config(extraction));
            assert!(error.contains(expected), "{extraction}: {error}");
        }
    }

    #[test]
    fn cli_overrides_are_applied_before_validation() {
        let text = minimal_config("").replace("\"/tmp/stash\"", "\"relative/path\"");
        let config = load_config_str(
            &text,
            &CliOverrides {
                mount_point: Some("/mnt/override".into()),
            },
        )
        .unwrap();
        assert_eq!(config.mount_point, Path::new("/mnt/override"));
    }

    #[test]
    fn an_environment_mount_point_skips_only_the_authored_mount_requirement() {
        let at_runtime = |text: &str| {
            load_config_str(
                text,
                &CliOverrides {
                    mount_point: Some("/mnt/runtime".into()),
                },
            )
        };
        let text = minimal_config("").replace("mount_point = \"/tmp/stash\"\n", "");

        let config = at_runtime(&text).unwrap();
        assert_eq!(config.mount_point, Path::new("/mnt/runtime"));

        let too_long_text = text.replace("version = 1\n", &format!("version = 1\n{TOO_LONG}\n"));
        assert_eq!(
            validation_message(at_runtime(&too_long_text).unwrap_err()),
            too_long("refresh_interval_seconds"),
        );
    }

    #[test]
    fn a_minimal_context_uses_the_documented_defaults() {
        let config = load(&minimal_config("")).unwrap();
        assert_eq!(config.cache_max_bytes, 1 << 30, "1 GiB");
        assert_eq!(
            config.refresh_interval_seconds, 0,
            "no record is fetched again"
        );
        assert_eq!(config.expiry_interval_seconds, 0, "no file leaves by age");
        assert_eq!(
            config.writers(stash_backend::WriteBack::Trajectory).count(),
            0
        );
    }

    #[test]
    fn an_expiry_of_zero_is_read_at_the_top_and_for_a_source() {
        let source = minimal_config("expiry_interval_seconds = 0").replace(
            "kind = \"agentcore-memory\"\n",
            "kind = \"agentcore-memory\"\nexpiry_interval_seconds = 0\n",
        );
        let config = load(&source).unwrap();
        assert_eq!(config.expiry_interval_seconds, 0);
        assert_eq!(config.sources[0].config.expiry_interval_seconds(), Some(0));
    }

    #[test]
    fn a_source_reads_its_own_refresh_and_expiry_intervals() {
        let source = minimal_config("expiry_interval_seconds = 600").replace(
            "kind = \"agentcore-memory\"\n",
            "kind = \"agentcore-memory\"\nrefresh_interval_seconds = 30\n\
             expiry_interval_seconds = 90\n",
        );
        let config = load(&source).unwrap();
        assert_eq!(config.expiry_interval_seconds, 600);
        let team = &config.sources[0].config;
        assert_eq!(team.refresh_interval_seconds(), Some(30));
        assert_eq!(team.expiry_interval_seconds(), Some(90));
    }

    #[test]
    fn a_top_level_value_out_of_range_is_refused() {
        assert_eq!(
            refused(&minimal_config(TOO_LONG)),
            too_long("refresh_interval_seconds")
        );
        let negative = unread(&minimal_config("cache_max_bytes = -1"));
        assert!(
            negative.contains("invalid value: integer `-1`"),
            "{negative}"
        );
        assert!(negative.contains("line 3"), "{negative}");
    }

    #[test]
    fn a_cache_max_bytes_below_10_mb_is_refused_and_10_mb_is_taken() {
        for small in [0, 9_999_999] {
            assert_eq!(
                refused(&minimal_config(&format!("cache_max_bytes = {small}"))),
                format!("cache_max_bytes must be at least 10000000 (10 MB), got {small}")
            );
        }
        let floor = load(&minimal_config("cache_max_bytes = 10000000")).unwrap();
        assert_eq!(floor.cache_max_bytes, 10_000_000);
    }

    #[test]
    fn every_problem_is_reported_not_just_the_first() {
        let text = format!("{}{TOO_LONG}\n", minimal_config(TOO_LONG))
            .replace("\"/tmp/stash\"", "\"relative\"");
        assert_eq!(
            validation_messages(load(&text).unwrap_err()),
            [
                "mount_point must be an absolute path with no ~ in it; Stash does \
                 not expand ~ or resolve a relative path, so give an absolute path, got: relative"
                    .to_string(),
                too_long("sources.team.refresh_interval_seconds"),
                too_long("refresh_interval_seconds"),
            ]
        );
    }

    #[test]
    fn a_missing_mount_point_does_not_hide_other_problems() {
        let text = format!("{}{TOO_LONG}\n", minimal_config(TOO_LONG))
            .replace("mount_point = \"/tmp/stash\"\n", "");
        assert_eq!(
            validation_messages(load(&text).unwrap_err()),
            [
                "Required field missing: mount_point".to_string(),
                too_long("sources.team.refresh_interval_seconds"),
                too_long("refresh_interval_seconds"),
            ]
        );
    }

    #[test]
    fn a_source_name_is_one_folder_of_letters_digits_dashes_underscores_and_dots() {
        let named = |name: &str| {
            format!(
                "version = 1\nmount_point = \"/tmp/stash\"\n\n\
                 [sources.{name:?}]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\nauth = {{ sigv4 = {{}} }}\n"
            )
        };
        for name in ["..", "a/b"] {
            let error = refused(&named(name));
            assert!(
                error.contains("is not a valid mount name"),
                "{name}: {error}"
            );
        }
        // A name is also a token in a hook command that a shell runs.
        for name in ["my mount", "a;rm -rf x", "a$(id)"] {
            let error = refused(&named(name));
            assert!(
                error.contains("must use only letters, digits"),
                "{name}: {error}"
            );
        }
        for name in ["_team-1.mem_x", ".team"] {
            let config = load(&named(name)).unwrap();
            assert_eq!(config.sources[0].name.as_str(), name);
        }
    }

    #[test]
    fn an_unknown_harness_is_refused_at_its_line_with_the_known_ones() {
        let error = unread(&minimal_config(r#"harnesses = ["claude", "cursor"]"#));
        assert!(
            error.contains("unknown harness \"cursor\", expected one of claude, kiro, codex"),
            "{error}"
        );
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn a_harness_named_two_times_is_refused_and_an_empty_list_installs_none() {
        let error = refused(&minimal_config(r#"harnesses = ["kiro", "kiro"]"#));
        assert_eq!(
            error,
            "harnesses[1] repeats \"kiro\" (first at harnesses[0]); list each harness once"
        );
        assert!(
            load(&minimal_config("harnesses = []"))
                .unwrap()
                .harnesses
                .is_empty()
        );
    }
}
