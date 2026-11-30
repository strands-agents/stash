//! What `stash update` changes in a mount: the plan from the stored config of
//! the mount to a new one. The CLI and the daemon make the same plan from the
//! same texts, so the plan reads no file.
//!
//! The *read identity* of a source is its config after the defaults, without
//! the keys that do not change what the source reads: `description`, the
//! intervals, and `write`. A source whose read identity changes starts again
//! with no files.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use stash_backend::{Source, WriteBack};

use crate::fingerprint::canonical_json;
use crate::parse::parse_document;
use crate::sources::VisitSource;
use crate::{
    COMMON_KEYS, CliOverrides, ConfigError, MountConfig, configuration_fingerprint, defaults,
    load_config_str, template,
};

/// The keys of the mount that an update does not change.
const FIXED_KEYS: [&str; 3] = ["mount_point", "cache_max_bytes", "telemetry"];

/// What an update of a mount changes. Each list follows the order of the
/// sources in the new config, and then in the stored one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdatePlan {
    /// Each source that only the new config has.
    pub added: Vec<String>,
    /// Each source that the new config leaves out. Its files go.
    pub removed: Vec<String>,
    /// Each source whose read identity changes. Its files go.
    pub read_changed: Vec<String>,
    /// Each source whose read identity stays, and whose description or
    /// interval in effect changes.
    pub common_only: Vec<String>,
    /// Each writer with a kind that starts, stops, or moves.
    pub writers: Vec<WriterChange>,
    /// The new `[extraction]` setting, when it changes.
    pub extraction: Option<bool>,
    /// Whether `harnesses` changes, so that `attach` must run again.
    pub harnesses: bool,
    /// Whether the new text differs from the stored one, as
    /// `configuration_fingerprint` compares them. An update saves a new text
    /// also when nothing else changes, for example a default value written out.
    pub new_text: bool,
}

impl UpdatePlan {
    /// Whether the plan names no change: the new text is the stored one,
    /// other than in its layout.
    pub fn is_empty(&self) -> bool {
        *self == UpdatePlan::default()
    }
}

/// The kinds of one writer, when one of them is not [`KindChange::Same`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriterChange {
    /// The name of the source that writes.
    pub writer: String,
    /// Each kind that the writer writes in the stored or the new config.
    pub kinds: Vec<(WriteBack, KindChange)>,
}

/// What an update does to one kind of a writer, by the parts of its
/// destination (`Ingests::destination`) in the stored and the new config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KindChange {
    Start,
    Stop,
    Move,
    Same,
}

/// Why an update refuses the new config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `mount_point`, `cache_max_bytes`, or `telemetry` changes.
    FixedKey(&'static str),
    /// The new config does not read, or does not pass its checks.
    Invalid(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::FixedKey(key) => write!(f, "an update cannot change `{key}`"),
            Refusal::Invalid(problem) => f.write_str(problem),
        }
    }
}

/// The plan from `stored` to `new`, two config templates of one mount with the
/// values `bindings`. Give each text as the daemon resolves it: on AgentCore
/// Runtime, `overrides` holds the mount point in effect, and the authored one
/// is not compared.
pub fn update_plan(
    stored: &str,
    new: &str,
    bindings: &BTreeMap<String, String>,
    overrides: &CliOverrides,
) -> Result<UpdatePlan, Refusal> {
    let new_config = resolve(new, bindings, overrides)?;
    // A stored config that this Stash does not read is compared as written:
    // an update is how it gets fixed.
    let old_config = resolve(stored, bindings, overrides).unwrap_or(None);
    let document = |text: &str| {
        let mut document = parse_document(text).map_err(invalid)?;
        if overrides.mount_point.is_some()
            && let Some(table) = document.as_object_mut()
        {
            table.remove("mount_point");
        }
        Ok::<_, Refusal>(document)
    };
    let (old_document, new_document) = (document(stored)?, document(new)?);
    // The same config in another layout, or with `1.0` for `1`: a
    // destination of its own text can spell a value in another way.
    if canonical_json(&old_document) == canonical_json(&new_document) {
        return Ok(UpdatePlan::default());
    }
    let mut plan = match (old_config, new_config) {
        (Some(old), Some(new)) => resolved_plan(&old, &new)?,
        _ => pending_plan(&old_document, &new_document)?,
    };
    plan.new_text = true;
    Ok(plan)
}

/// The identity of the stored config of mount `name` that a plan reads: its
/// template `stored`, and its `bindings`. `configuration_fingerprint` hashes
/// no binding, so the base adds them.
pub fn update_base(
    name: &str,
    stored: &str,
    bindings: &BTreeMap<String, String>,
) -> crate::Result<String> {
    let values: Map<String, Value> = bindings
        .iter()
        .map(|(variable, value)| (variable.clone(), Value::String(value.clone())))
        .collect();
    let configuration = configuration_fingerprint(name, stored)?;
    let values = canonical_json(&Value::Object(values));
    Ok(digest([configuration.as_str(), values.as_str()]))
}

/// The config of the template `text` with `bindings`, or `None` while a
/// variable of it has no value.
fn resolve(
    text: &str,
    bindings: &BTreeMap<String, String>,
    overrides: &CliOverrides,
) -> Result<Option<MountConfig>, Refusal> {
    let variables = template::variables(text).map_err(invalid)?;
    if variables
        .iter()
        .any(|variable| !bindings.contains_key(variable))
    {
        return Ok(None);
    }
    let text = template::substitute(text, bindings).map_err(invalid)?;
    load_config_str(&text, overrides).map(Some).map_err(invalid)
}

fn invalid(error: ConfigError) -> Refusal {
    Refusal::Invalid(error.to_string())
}

/// The first key of [`FIXED_KEYS`] that `changed` marks, as a refusal.
fn fixed(changed: [bool; 3]) -> Result<(), Refusal> {
    match FIXED_KEYS
        .into_iter()
        .zip(changed)
        .find(|(_, changed)| *changed)
    {
        Some((key, _)) => Err(Refusal::FixedKey(key)),
        None => Ok(()),
    }
}

/// The plan between two configs that resolve, each after its defaults.
fn resolved_plan(old: &MountConfig, new: &MountConfig) -> Result<UpdatePlan, Refusal> {
    fixed([
        old.mount_point != new.mount_point,
        old.cache_max_bytes != new.cache_max_bytes,
        old.telemetry_export != new.telemetry_export,
    ])?;
    let mut plan = compare(&Side::resolved(old)?, &Side::resolved(new)?);
    plan.extraction = (old.extracts() != new.extracts()).then_some(new.extracts());
    plan.harnesses = old.harnesses != new.harnesses;
    Ok(plan)
}

/// The plan when a config waits for `bind`: it compares the templates as
/// written, because no code reads a template into the config's types until
/// its last value.
fn pending_plan(old: &Value, new: &Value) -> Result<UpdatePlan, Refusal> {
    let written = |document: &Value, key: &str| document.get(key).map(canonical_json);
    let cache = |document: &Value| {
        let written = document.get("cache_max_bytes").and_then(Value::as_u64);
        written.unwrap_or(defaults::CACHE_MAX_BYTES)
    };
    // An empty `[telemetry]` exports nothing, as no table does.
    let export = |document: &Value| {
        let export = document
            .get("telemetry")
            .and_then(|table| table.get("export"));
        export.map(canonical_json)
    };
    fixed([
        written(old, "mount_point") != written(new, "mount_point"),
        cache(old) != cache(new),
        export(old) != export(new),
    ])?;
    let mut plan = compare(&Side::pending(old), &Side::pending(new));
    let extracts = |document: &Value| {
        document
            .get("extraction")
            .and_then(|table| table.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    plan.extraction = (extracts(old) != extracts(new)).then_some(extracts(new));
    plan.harnesses = written(old, "harnesses") != written(new, "harnesses");
    Ok(plan)
}

/// What the plan compares of the sources of one config.
struct Side {
    sources: Vec<(String, Seen)>,
    /// The intervals of a source that sets none.
    refresh: u64,
    expiry: u64,
}

/// What the plan compares of one source.
struct Seen {
    /// The read identity, as canonical JSON.
    identity: String,
    description: String,
    refresh: Option<u64>,
    expiry: Option<u64>,
    /// Each kind that the source writes, with what tells where it writes:
    /// its destination (`Ingests::destination`), or in a template, the
    /// source table as written for that kind ([`as_written`]).
    destinations: Vec<(WriteBack, String)>,
}

impl Side {
    fn resolved(config: &MountConfig) -> Result<Self, Refusal> {
        let sources = config
            .sources
            .iter()
            .map(|entry| {
                let mut table = entry.config.clone().visit(Table).map_err(|error| {
                    Refusal::Invalid(format!("sources.{}: {error}", entry.name))
                })?;
                table.insert("kind".to_string(), entry.config.kind().into());
                let destinations = WriteBack::ALL
                    .into_iter()
                    .filter_map(|what| {
                        let parts = entry.config.destination(what)?;
                        Some((what, canonical_json(&Value::from(parts))))
                    })
                    .collect();
                let seen = Seen {
                    identity: identity(table),
                    description: entry.config.description().to_string(),
                    refresh: entry.config.refresh_interval_seconds(),
                    expiry: entry.config.expiry_interval_seconds(),
                    destinations,
                };
                Ok((entry.name.to_string(), seen))
            })
            .collect::<Result<_, Refusal>>()?;
        Ok(Side {
            sources,
            refresh: config.refresh_interval_seconds,
            expiry: config.expiry_interval_seconds,
        })
    }

    /// The sources of `document`, a template as written.
    fn pending(document: &Value) -> Self {
        let tables = document.get("sources").and_then(Value::as_object);
        let sources = tables
            .into_iter()
            .flatten()
            .map(|(name, table)| {
                let table = table.as_object().cloned().unwrap_or_default();
                let number = |key: &str| table.get(key).and_then(Value::as_u64);
                let seen = Seen {
                    description: table
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    refresh: number("refresh_interval_seconds"),
                    expiry: number("expiry_interval_seconds"),
                    destinations: WriteBack::ALL
                        .into_iter()
                        .filter_map(|what| Some((what, as_written(&table, what)?)))
                        .collect(),
                    identity: identity(table),
                };
                (name.clone(), seen)
            })
            .collect();
        let interval =
            |key: &str, default: u64| document.get(key).and_then(Value::as_u64).unwrap_or(default);
        Side {
            sources,
            refresh: interval(
                "refresh_interval_seconds",
                defaults::REFRESH_INTERVAL_SECONDS,
            ),
            expiry: interval("expiry_interval_seconds", defaults::EXPIRY_INTERVAL_SECONDS),
        }
    }

    fn find(&self, name: &str) -> Option<&Seen> {
        self.sources
            .iter()
            .find(|(source, _)| source == name)
            .map(|(_, seen)| seen)
    }
}

/// The config of one source as serde writes it, after its defaults.
struct Table;

impl VisitSource for Table {
    type Output = serde_json::Result<Map<String, Value>>;

    fn visit<S: Source>(self, config: S::Config) -> Self::Output {
        serde_json::to_value(config).and_then(serde_json::from_value)
    }
}

/// The table under `write` that turns on a write back, in each kind.
const WRITE: &str = "write";

/// The read identity of the source table `table`, as canonical JSON.
fn identity(mut table: Map<String, Value>) -> String {
    for key in COMMON_KEYS.into_iter().chain([WRITE]) {
        table.remove(key);
    }
    canonical_json(&Value::Object(table))
}

/// The key under [`WRITE`] that turns on a write of `what`.
fn write_key(what: WriteBack) -> &'static str {
    match what {
        WriteBack::Trajectory => "trajectory",
        WriteBack::Notes => "notes",
    }
}

/// The source table `table` of a template, as written, without its common
/// keys and with only the write of `what` under [`WRITE`], or `None` when it
/// does not write `what`. Each key of a kind can pick where it writes, so a
/// change of any of them moves the kind.
fn as_written(table: &Map<String, Value>, what: WriteBack) -> Option<String> {
    let write = table.get(WRITE)?.get(write_key(what))?.clone();
    let mut table = table.clone();
    for key in COMMON_KEYS {
        table.remove(key);
    }
    let mut only = Map::new();
    only.insert(write_key(what).to_string(), write);
    table.insert(WRITE.to_string(), Value::Object(only));
    Some(canonical_json(&Value::Object(table)))
}

/// The sources and the writers that change from `old` to `new`.
fn compare(old: &Side, new: &Side) -> UpdatePlan {
    let mut plan = UpdatePlan::default();
    for (name, seen) in &new.sources {
        let Some(was) = old.find(name) else {
            plan.added.push(name.clone());
            continue;
        };
        if was.identity != seen.identity {
            plan.read_changed.push(name.clone());
        } else if was.description != seen.description
            || was.refresh.unwrap_or(old.refresh) != seen.refresh.unwrap_or(new.refresh)
            || was.expiry.unwrap_or(old.expiry) != seen.expiry.unwrap_or(new.expiry)
        {
            plan.common_only.push(name.clone());
        }
    }
    plan.removed = old
        .sources
        .iter()
        .map(|(name, _)| name)
        .filter(|name| new.find(name).is_none())
        .cloned()
        .collect();
    let writers = new
        .sources
        .iter()
        .map(|(name, _)| name)
        .chain(&plan.removed);
    plan.writers = writers
        .filter_map(|name| writer_change(name, old.find(name), new.find(name)))
        .collect();
    plan
}

/// The kinds of the writer `name`, when one of them starts, stops, or moves.
fn writer_change(name: &str, old: Option<&Seen>, new: Option<&Seen>) -> Option<WriterChange> {
    let destination = |seen: Option<&Seen>, what: WriteBack| {
        let (_, destination) = seen?.destinations.iter().find(|(kind, _)| *kind == what)?;
        Some(destination.clone())
    };
    let kinds: Vec<(WriteBack, KindChange)> = WriteBack::ALL
        .into_iter()
        .filter_map(|what| {
            let change = match (destination(old, what), destination(new, what)) {
                (None, None) => return None,
                (None, Some(_)) => KindChange::Start,
                (Some(_), None) => KindChange::Stop,
                (Some(old), Some(new)) if old == new => KindChange::Same,
                (Some(_), Some(_)) => KindChange::Move,
            };
            Some((what, change))
        })
        .collect();
    kinds
        .iter()
        .any(|(_, change)| *change != KindChange::Same)
        .then(|| WriterChange {
            writer: name.to_string(),
            kinds,
        })
}

/// The hex SHA-256 of `parts`, each after its length, so that the parts `ab`
/// and `c` differ from `a` and `bc`.
fn digest<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MEMORY_ARN, SIGNED};

    /// A web search: a source that writes nothing back.
    const WEB: &str = "[sources.web]\nkind = \"gateway.web-search\"\n\
        gateway_url = \"https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp\"\n\
        target = \"t\"\n";

    /// A config with `top` after the mount point, and then `sources`.
    fn config(top: &str, sources: &str) -> String {
        format!("version = 1\nmount_point = \"/tmp/stash\"\n{top}\n\n{sources}")
    }

    /// The memory source `name`, with `keys` in its table.
    fn memory(name: &str, keys: &str) -> String {
        format!(
            "[sources.{name}]\nkind = \"agentcore-memory\"\narn = \"{MEMORY_ARN}\"\n{SIGNED}{keys}\n"
        )
    }

    /// The plan with no bindings.
    fn plan(stored: &str, new: &str) -> Result<UpdatePlan, Refusal> {
        update_plan(stored, new, &BTreeMap::new(), &CliOverrides::default())
    }

    /// The plan of a new text that changes nothing else.
    fn new_text() -> UpdatePlan {
        UpdatePlan {
            new_text: true,
            ..UpdatePlan::default()
        }
    }

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(variable, value)| (variable.to_string(), value.to_string()))
            .collect()
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn writer(name: &str, kinds: &[(WriteBack, KindChange)]) -> WriterChange {
        WriterChange {
            writer: name.to_string(),
            kinds: kinds.to_vec(),
        }
    }

    const BOTH: &str =
        "write.trajectory.actor = \"alice\"\nwrite.notes.namespace = \"/notes/alice/\"";

    #[test]
    fn a_value_spelled_in_another_way_gives_an_empty_plan() {
        let plugin = |limit: &str| {
            config(
                "",
                &format!(
                    "[sources.p]\nkind = \"plugin\"\nplugin = \"notes\"\n\
                     write.trajectory = {{}}\nsettings = {{ limit = {limit} }}\n"
                ),
            )
        };
        assert_eq!(
            plan(&plugin("1"), &plugin("1.0")),
            Ok(UpdatePlan::default())
        );
    }

    #[test]
    fn a_default_fixed_key_written_out_is_no_change_also_when_a_config_waits() {
        let waits = memory("team", "write.trajectory.actor = \"${a}\"");
        let stored = config("", &waits);
        let written = config(
            &format!("cache_max_bytes = {}", defaults::CACHE_MAX_BYTES),
            &waits,
        );
        assert_eq!(plan(&stored, &written), Ok(new_text()));
        let empty = config("telemetry = {}", &waits);
        assert_eq!(plan(&stored, &empty), Ok(new_text()));
        let other = config("cache_max_bytes = 20000000", &waits);
        assert_eq!(
            plan(&stored, &other),
            Err(Refusal::FixedKey("cache_max_bytes"))
        );
    }

    #[test]
    fn the_same_config_in_another_layout_gives_an_empty_plan() {
        let stored = config("", &memory("team", "write.trajectory.actor = \"alice\""));
        let new = format!(
            "# The same mount.\nmount_point = \"/tmp/stash\"\nversion = 1\n\
             sources.team = {{ write = {{ trajectory = {{ actor = \"alice\" }} }}, auth = {{ sigv4 = {{}} }}, \
             arn = \"{MEMORY_ARN}\", kind = \"agentcore-memory\" }}\n"
        );
        let planned = plan(&stored, &new).unwrap();
        assert!(planned.is_empty(), "{planned:?}");
    }

    #[test]
    fn a_stored_config_that_this_stash_no_longer_reads_is_compared_as_written() {
        let stored = config("cache_ttl_seconds = 60", &memory("team", BOTH));
        let new = config("", &memory("team", BOTH));
        assert_eq!(plan(&stored, &new), Ok(new_text()));
    }

    #[test]
    fn a_new_source_table_is_added_and_nothing_else_changes() {
        let stored = config("", &memory("team", BOTH));
        let new = config("", &format!("{}{WEB}", memory("team", BOTH)));
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                added: names(&["web"]),
                ..new_text()
            })
        );
    }

    #[test]
    fn a_source_that_the_new_config_leaves_out_is_removed_and_each_of_its_kinds_stops() {
        let stored = config("", &format!("{}{WEB}", memory("team", BOTH)));
        let new = config("", WEB);
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                removed: names(&["team"]),
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Stop),
                        (WriteBack::Notes, KindChange::Stop),
                    ]
                )],
                ..new_text()
            })
        );
    }

    #[test]
    fn another_read_identity_changes_the_source_and_no_kind_of_a_writer_whose_destination_stays() {
        let stored = config("", &format!("{}{WEB}", memory("team", BOTH)));
        let new = config(
            "",
            &format!(
                "{}{}",
                memory("team", &format!("{BOTH}\nnamespaces = [\"/team/*\"]")),
                WEB.replace("target = \"t\"", "target = \"u\"")
            ),
        );
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                read_changed: names(&["team", "web"]),
                ..new_text()
            }),
            "the destinations of team stay, so no kind of it is in `writers`"
        );
    }

    #[test]
    fn a_description_or_an_interval_of_a_source_changes_only_its_common_keys() {
        let stored = config("", &format!("{}{WEB}", memory("team", BOTH)));
        let new = config(
            "",
            &format!(
                "{}{WEB}refresh_interval_seconds = 60\n",
                memory("team", &format!("{BOTH}\ndescription = \"Team notes\""))
            ),
        );
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                common_only: names(&["team", "web"]),
                ..new_text()
            })
        );
    }

    #[test]
    fn an_interval_of_the_mount_changes_each_source_that_sets_none_of_its_own() {
        let sources = format!("{}{WEB}expiry_interval_seconds = 60\n", memory("team", ""));
        let stored = config("", &sources);
        let new = config("expiry_interval_seconds = 600", &sources);
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                common_only: names(&["team"]),
                ..new_text()
            }),
            "web keeps its own expiry"
        );
    }

    #[test]
    fn a_write_key_that_turns_on_starts_its_kind_and_the_other_kind_stays() {
        let stored = config("", &memory("team", "write.trajectory.actor = \"alice\""));
        let new = config("", &memory("team", BOTH));
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Same),
                        (WriteBack::Notes, KindChange::Start),
                    ]
                )],
                ..new_text()
            })
        );
    }

    #[test]
    fn a_write_key_that_turns_off_stops_its_kind() {
        let stored = config("", &memory("team", BOTH));
        let new = config(
            "",
            &memory("team", "write.notes.namespace = \"/notes/alice/\""),
        );
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Stop),
                        (WriteBack::Notes, KindChange::Same),
                    ]
                )],
                ..new_text()
            })
        );
    }

    #[test]
    fn another_actor_or_namespace_moves_its_kind_to_the_new_destination() {
        let stored = config("", &memory("team", BOTH));
        let new = config(
            "",
            &memory(
                "team",
                "write.trajectory.actor = \"bob\"\nwrite.notes.namespace = \"/notes/bob/\"",
            ),
        );
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Move),
                        (WriteBack::Notes, KindChange::Move),
                    ]
                )],
                ..new_text()
            })
        );
    }

    #[test]
    fn another_store_moves_each_kind_of_a_writer_whose_actor_and_namespace_stay() {
        let endpoint = "endpoint = \"https://memory.example.com\"";
        let stored = config("", &memory("team", BOTH));
        let new = config("", &memory("team", &format!("{BOTH}\n{endpoint}")));
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                read_changed: names(&["team"]),
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Move),
                        (WriteBack::Notes, KindChange::Move),
                    ]
                )],
                ..new_text()
            })
        );
    }

    #[test]
    fn extraction_turned_on_or_off_is_its_new_setting_and_changes_no_source() {
        let off = config("", &memory("team", BOTH));
        let on = config("extraction = { enabled = true }", &memory("team", BOTH));
        assert_eq!(
            plan(&off, &on),
            Ok(UpdatePlan {
                extraction: Some(true),
                ..new_text()
            })
        );
        assert_eq!(
            plan(&on, &off),
            Ok(UpdatePlan {
                extraction: Some(false),
                ..new_text()
            })
        );
    }

    #[test]
    fn a_change_of_harnesses_is_a_flag_and_not_a_refusal() {
        let stored = config("", &memory("team", ""));
        let new = config("harnesses = [\"claude\"]", &memory("team", ""));
        assert_eq!(
            plan(&stored, &new),
            Ok(UpdatePlan {
                harnesses: true,
                ..new_text()
            })
        );
    }

    #[test]
    fn each_fixed_key_refuses_with_its_name() {
        let stored = config("", &memory("team", ""));
        let changes = [
            ("mount_point", stored.replace("/tmp/stash", "/tmp/other")),
            (
                "cache_max_bytes",
                config("cache_max_bytes = 20000000", &memory("team", "")),
            ),
            (
                "telemetry",
                config(
                    "[telemetry.export]\nendpoint = \"https://collector.example\"",
                    &memory("team", ""),
                ),
            ),
        ];
        for (key, new) in changes {
            assert_eq!(plan(&stored, &new), Err(Refusal::FixedKey(key)), "{key}");
        }
    }

    #[test]
    fn with_a_mount_point_in_effect_the_authored_one_is_not_compared() {
        let stored = config("", &memory("team", ""));
        let new = stored.replace("/tmp/stash", "/tmp/other");
        let runtime = CliOverrides {
            mount_point: Some("/mnt/runtime".into()),
        };
        let planned = update_plan(&stored, &new, &BTreeMap::new(), &runtime);
        assert_eq!(planned, Ok(UpdatePlan::default()));

        let pending = |text: &str| text.replace("arn = ", "description = \"${d}\"\narn = ");
        let planned = update_plan(
            &pending(&stored),
            &pending(&new),
            &BTreeMap::new(),
            &runtime,
        );
        assert_eq!(
            planned,
            Ok(UpdatePlan::default()),
            "also for a pending mount"
        );
    }

    #[test]
    fn a_new_variable_with_no_value_moves_each_kind_whose_source_table_changes_as_written() {
        let stored = config("", &memory("team", BOTH));
        let read = config(
            "",
            &memory("team", &format!("{BOTH}\nnamespaces = [\"/${{team}}/*\"]")),
        );
        assert_eq!(
            plan(&stored, &read),
            Ok(UpdatePlan {
                read_changed: names(&["team"]),
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Move),
                        (WriteBack::Notes, KindChange::Move),
                    ]
                )],
                ..new_text()
            }),
            "a template is text, so each key of its source can pick where it writes"
        );

        let actor = config(
            "",
            &memory(
                "team",
                "write.trajectory.actor = \"${actor}\"\nwrite.notes.namespace = \"/notes/alice/\"",
            ),
        );
        assert_eq!(
            plan(&stored, &actor),
            Ok(UpdatePlan {
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Move),
                        (WriteBack::Notes, KindChange::Same),
                    ]
                )],
                ..new_text()
            }),
            "the notes, and each other key, stay as written"
        );

        let other = config(
            "",
            &format!(
                "{}{}",
                memory("team", BOTH),
                memory("other", "write.trajectory.actor = \"${actor}\"")
            ),
        );
        assert_eq!(
            plan(&stored, &other),
            Ok(UpdatePlan {
                added: names(&["other"]),
                writers: vec![writer(
                    "other",
                    &[(WriteBack::Trajectory, KindChange::Start)]
                )],
                ..new_text()
            }),
            "a source that stays as written keeps each destination"
        );

        let bound = values(&[("actor", "alice")]);
        let templated = config("", &memory("team", "write.trajectory.actor = \"${actor}\""));
        let added = config(
            "",
            &format!(
                "{}{WEB}",
                memory("team", "write.trajectory.actor = \"${actor}\"")
            ),
        );
        assert_eq!(
            update_plan(&templated, &added, &bound, &CliOverrides::default()),
            Ok(UpdatePlan {
                added: names(&["web"]),
                ..new_text()
            }),
            "a variable with a value is not new"
        );
    }

    #[test]
    fn a_kind_of_a_waiting_config_moves_when_a_key_of_its_source_changes_and_stays_when_only_a_common_key_does()
     {
        let stored = config("", &memory("team", BOTH));
        let templated = config(
            "",
            &format!(
                "[sources.team]\nkind = \"agentcore-memory\"\narn = \"${{arn}}\"\n{SIGNED}{BOTH}\n"
            ),
        );
        assert_eq!(
            plan(&stored, &templated),
            Ok(UpdatePlan {
                read_changed: names(&["team"]),
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Move),
                        (WriteBack::Notes, KindChange::Move),
                    ]
                )],
                ..new_text()
            })
        );
        assert_eq!(
            plan(&templated, &templated.replace("alice", "bob")),
            Ok(UpdatePlan {
                writers: vec![writer(
                    "team",
                    &[
                        (WriteBack::Trajectory, KindChange::Move),
                        (WriteBack::Notes, KindChange::Move),
                    ]
                )],
                ..new_text()
            }),
            "also when both configs wait"
        );
        let described = templated.replace("kind = ", "description = \"Team\"\nkind = ");
        assert_eq!(
            plan(&templated, &described),
            Ok(UpdatePlan {
                common_only: names(&["team"]),
                ..new_text()
            }),
            "a source that stays as written keeps each destination"
        );
    }

    #[test]
    fn a_pending_mount_compares_its_templates_as_written() {
        let templated = "namespaces = [\"/${team}/*\"]";
        let stored = config("", &memory("team", templated));
        let described = config(
            "",
            &memory(
                "team",
                &format!("{templated}\ndescription = \"Team notes\""),
            ),
        );
        assert_eq!(
            plan(&stored, &described),
            Ok(UpdatePlan {
                common_only: names(&["team"]),
                ..new_text()
            })
        );

        let resolved = config(
            "",
            &memory(
                "team",
                "namespaces = [\"/team/*\"]\nwrite.trajectory.actor = \"alice\"",
            ),
        );
        assert_eq!(
            plan(&stored, &resolved),
            Ok(UpdatePlan {
                read_changed: names(&["team"]),
                writers: vec![writer(
                    "team",
                    &[(WriteBack::Trajectory, KindChange::Start)]
                )],
                ..new_text()
            }),
            "a config that resolves still says where its writer writes"
        );
    }

    #[test]
    fn a_default_value_written_out_keeps_the_read_identity_and_is_a_new_text() {
        let plugin = "[sources.p]\nkind = \"plugin\"\nplugin = \"notes\"\n";
        let stored = config("", &format!("{}{plugin}", memory("team", "")));
        let defaults = format!(
            "cache_max_bytes = {}\nrefresh_interval_seconds = 0",
            defaults::CACHE_MAX_BYTES
        );
        let new = config(
            &defaults,
            &format!(
                "{}{plugin}write = {{}}\nsettings = {{}}\n",
                memory("team", "namespaces = [\"/*\"]")
            ),
        );
        assert_eq!(plan(&stored, &new), Ok(new_text()));
    }

    #[test]
    fn a_new_config_that_does_not_pass_its_checks_is_refused_with_its_problem() {
        let stored = config("", &memory("team", ""));
        let new = stored.replace("kind = \"agentcore-memory\"", "kind = \"agentcore-memry\"");
        let Err(Refusal::Invalid(problem)) = plan(&stored, &new) else {
            panic!("the new config is refused");
        };
        assert!(
            problem.contains("unknown variant `agentcore-memry`"),
            "{problem}"
        );
    }

    #[test]
    fn the_base_changes_with_a_binding_and_not_with_key_order() {
        let stored = config("", &memory("team", "write.trajectory.actor = \"${actor}\""));
        let reordered = format!(
            "mount_point = \"/tmp/stash\"\nversion = 1\n\n[sources.team]\n\
             write.trajectory.actor = \"${{actor}}\"\n{SIGNED}arn = \"{MEMORY_ARN}\"\n\
             kind = \"agentcore-memory\"\n"
        );
        let base = |text: &str, bindings: &[(&str, &str)]| {
            update_base("m", text, &values(bindings)).unwrap()
        };
        let alice = [("actor", "alice")];
        assert_eq!(base(&stored, &alice), base(&reordered, &alice));
        assert_ne!(base(&stored, &alice), base(&stored, &[("actor", "bob")]));
        assert_ne!(base(&stored, &alice), base(&stored, &[]));
    }
}
