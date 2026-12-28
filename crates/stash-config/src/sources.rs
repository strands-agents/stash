//! The one list of kinds: the config of each source by its kind, the reader of
//! each `[sources.<name>]` table, and [`VisitSource`], which gives a source's
//! config with the type of its kind to the code that starts it.

use std::fmt;

use indexmap::IndexMap;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use stash_backend::{Source, WriteBack};
use stash_backend_agentcore_memory::AgentCoreMemory;
use stash_backend_gateway::{AwsContext, KnowledgeBase, WebSearch};
use stash_backend_mcp::Mcp;
use stash_backend_plugin::Plugin;
use stash_backend_s3::S3;
use toml::Spanned;

use crate::ConfigError;

/// What to do with the config of one source, given the type of its kind. The
/// daemon starts each source through it, so this crate starts nothing.
pub trait VisitSource {
    type Output;

    fn visit<S: Source>(self, config: S::Config) -> Self::Output;
}

/// The one list of kinds. Each line is a kind, as the `kind` key of a
/// `[sources.<name>]` table names it, and the `Source` type that runs it. A
/// line marked `memory` is a memory kind: its config must have the keys that
/// each memory kind has (`MemoryKeys`), or the list does not compile. A line
/// marked `gateway` is a Gateway target, and `check` refuses its source when
/// its endpoint does not resolve (`GatewayKeys::endpoint`). It makes
/// `AnySourceConfig`, with one variant for each kind that is named as the type
/// and holds the kind's `Config`.
macro_rules! sources {
    (@lines [$($done:tt)*]) => {
        sources!(@registry [$($done)*]);
    };
    (@lines [$($done:tt)*] memory $kind:literal => $source:ident, $($rest:tt)*) => {
        sources!(@memory $source);
        sources!(@lines [$($done)* ($kind, $source, true, [])] $($rest)*);
    };
    (@lines [$($done:tt)*] gateway $kind:literal => $source:ident, $($rest:tt)*) => {
        sources!(@lines [$($done)* ($kind, $source, false, [stash_backend::GatewayKeys::endpoint])] $($rest)*);
    };
    (@lines [$($done:tt)*] $kind:literal => $source:ident, $($rest:tt)*) => {
        sources!(@lines [$($done)* ($kind, $source, false, [])] $($rest)*);
    };

    (@memory $source:ident) => {
        const _: fn() = {
            fn memory_kind<C: stash_backend::MemoryKeys>() {}
            memory_kind::<<$source as Source>::Config>
        };
    };

    (@registry [$(($kind:literal, $source:ident, $warms:literal, [$($check:path)?]))+]) => {
        /// The config of one source, of one of the listed kinds.
        #[derive(Clone, Debug, PartialEq)]
        pub enum AnySourceConfig {
            $($source(<$source as Source>::Config),)+
        }

        impl AnySourceConfig {
            /// Each kind, as the `kind` key names it, for example
            /// `agentcore-memory` or `gateway.web-search`.
            pub const KINDS: &'static [&'static str] = &[$($kind),+];

            /// What the kind refuses beyond the types of its keys: the
            /// endpoint of a Gateway kind, and the kind's own rules between
            /// keys.
            pub(crate) fn check(&self) -> Result<(), String> {
                match self {
                    $(Self::$source(config) => {
                        $($check(config)?;)?
                        $source::validate_config(config)
                    })+
                }
            }

            /// The config of `kind` from `table`, read into the types of the
            /// kind, with no [`check`](Self::check). `table` is the whole
            /// table but its `kind` key.
            pub(crate) fn of(kind: &str, table: &Map<String, Value>) -> Result<Self, KeyError> {
                $(
                    if kind == $kind {
                        return Ok(Self::$source(read_keys(table)?));
                    }
                )+
                // Serde's words, so that `hint` names the closest kind.
                let known: Vec<String> = Self::KINDS.iter().map(|kind| format!("`{kind}`")).collect();
                Err(KeyError {
                    path: "kind".to_string(),
                    message: format!("unknown variant `{kind}`, expected one of {}", known.join(", ")),
                    missing: false,
                })
            }

            /// The config of `kind` from `table`, checked by its kind.
            pub fn read(kind: &str, table: &Map<String, Value>) -> Result<Self, KeyError> {
                let config = Self::of(kind, table)?;
                config.check().map_err(KeyError::table)?;
                Ok(config)
            }

            /// The JSON schema of the config of `kind`.
            pub fn schema(kind: &str) -> Option<Value> {
                $(
                    if kind == $kind {
                        return Some(schema_of::<<$source as Source>::Config>());
                    }
                )+
                None
            }

            /// The JSON schema of one `[sources.<name>]` table: the config of
            /// one kind, and the `kind` key that names it.
            fn table_schema(generator: &mut SchemaGenerator) -> Value {
                let kinds = vec![$(
                    with_kind($kind, <<$source as Source>::Config as JsonSchema>::json_schema(generator)),
                )+];
                json!({ "oneOf": kinds })
            }

            pub fn kind(&self) -> &'static str {
                match self {
                    $(Self::$source(_) => $kind,)+
                }
            }

            /// What the source holds, for the agent. Each kind's config has
            /// the keys of every source, from `source_config!`.
            pub fn description(&self) -> &str {
                match self {
                    $(Self::$source(config) => &config.description,)+
                }
            }

            /// Seconds after a fetch when a record is fetched again, when
            /// the source sets it.
            pub fn refresh_interval_seconds(&self) -> Option<u64> {
                match self {
                    $(Self::$source(config) => config.refresh_interval_seconds,)+
                }
            }

            /// Seconds after its last write or read when a file leaves the
            /// mount, when the source sets it.
            pub fn expiry_interval_seconds(&self) -> Option<u64> {
                match self {
                    $(Self::$source(config) => config.expiry_interval_seconds,)+
                }
            }

            /// Whether a source of `kind` can have tools: its kind declares
            /// `invoke`.
            pub fn has_tools(kind: &str) -> bool {
                match kind {
                    $($kind => $source::CAPABILITIES.has(stash_backend::Capability::Invoke),)+
                    _ => false,
                }
            }

            /// Whether this source's config writes `what` back.
            pub fn writes(&self, what: WriteBack) -> bool {
                match self {
                    $(Self::$source(config) => $source::CAPABILITIES.writes(config, what),)+
                }
            }

            /// Where this source's config writes `what` back
            /// (`Ingests::destination`), or `None` when it does not write it.
            pub fn destination(&self, what: WriteBack) -> Option<Vec<String>> {
                match self {
                    $(Self::$source(config) => $source::CAPABILITIES.destination(config, what),)+
                }
            }

            /// Whether `attach` searches this source with the workspace's
            /// text. Only a kind marked `memory` does, so that text never goes
            /// to another service.
            pub fn warms_from_workspace(&self) -> bool {
                match self {
                    $(Self::$source(_) => $warms,)+
                }
            }

            /// Gives the config to `visitor`, with the type of its kind.
            pub fn visit<V: VisitSource>(self, visitor: V) -> V::Output {
                match self {
                    $(Self::$source(config) => visitor.visit::<$source>(config),)+
                }
            }
        }
    };

    ($($line:tt)+) => {
        sources!(@lines [] $($line)+);
    };
}

sources! {
    memory "agentcore-memory" => AgentCoreMemory,
    "mcp" => Mcp,
    "plugin" => Plugin,
    "s3" => S3,
    gateway "gateway.web-search" => WebSearch,
    gateway "gateway.bedrock-knowledge-bases" => KnowledgeBase,
    gateway "gateway.aws-context" => AwsContext,
}

/// One source as its table reads. Its name and what its kind refuses beyond
/// the types of its keys ([`AnySourceConfig::check`]) are not checked yet.
pub(crate) struct UncheckedSource {
    /// The table's key, for example `team`.
    pub(crate) name: String,
    pub(crate) config: AnySourceConfig,
}

impl UncheckedSource {
    /// Where the table is in the file, for a message.
    pub(crate) fn at(&self) -> String {
        format!("sources.{}", self.name)
    }
}

/// Each `[sources.<name>]` table of `text`, read into the config of its kind,
/// in the order of the file. Each table that does not read gives a problem
/// with the line of the table and the path of the bad key.
pub(crate) fn read_tables(
    text: &str,
    tables: IndexMap<String, Spanned<toml::Table>>,
) -> crate::Result<Vec<UncheckedSource>> {
    let mut sources = Vec::new();
    let mut problems = Vec::new();
    for (name, table) in tables {
        let line = text
            .get(..table.span().start)
            .map_or(1, |head| head.matches('\n').count() + 1);
        match read_table(table.into_inner()) {
            Ok(config) => sources.push(UncheckedSource { name, config }),
            Err(error) => {
                let problem = format!("line {line}, {}", error.at(&format!("sources.{name}")));
                problems.push(match crate::error::hint(&error.message) {
                    Some(hint) => format!("{problem}. {hint}"),
                    None => problem,
                });
            }
        }
    }
    if problems.is_empty() {
        Ok(sources)
    } else {
        Err(ConfigError::Validation(problems))
    }
}

/// The config of one source table: `kind` names the kind, and the other keys
/// are the config of that kind.
fn read_table(mut table: toml::Table) -> Result<AnySourceConfig, KeyError> {
    let kind = match table.remove("kind") {
        Some(toml::Value::String(kind)) => kind,
        Some(other) => {
            return Err(KeyError {
                path: "kind".to_string(),
                message: format!(
                    "invalid type: {}, expected the name of a kind",
                    other.type_str()
                ),
                missing: false,
            });
        }
        None => {
            return Err(KeyError {
                path: String::new(),
                message: "missing field `kind`".to_string(),
                missing: true,
            });
        }
    };
    let keys = crate::parse::table_to_map(table)
        .map_err(|error| KeyError::table(crate::types::validate::message_of(error)))?;
    AnySourceConfig::of(&kind, &keys)
}

/// `schema`, the schema of one kind's config, with the `kind` key that names
/// the kind.
fn with_kind(kind: &str, mut schema: Schema) -> Value {
    if let Some(object) = schema.as_object_mut() {
        if let Some(Value::Object(properties)) = object.get_mut("properties") {
            properties.insert("kind".to_string(), json!({ "const": kind }));
        }
        match object.get_mut("required") {
            Some(Value::Array(required)) => required.insert(0, json!("kind")),
            _ => {
                object.insert("required".to_string(), json!(["kind"]));
            }
        }
    }
    schema.to_value()
}

/// The JSON schema of the `[sources]` table: each source by its name.
pub(crate) fn sources_schema(generator: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "type": "object",
        "propertyNames": source_name_schema(),
        "additionalProperties": AnySourceConfig::table_schema(generator),
    })
}

/// A bad value in a source table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyError {
    /// The dotted path of the value inside the table, or empty for the table.
    pub path: String,
    pub message: String,
    /// Whether a required key is missing, which a draft that is still being
    /// written can be.
    pub missing: bool,
}

impl KeyError {
    /// A fault of the table as a whole, which no one key holds.
    pub fn table(message: impl Into<String>) -> Self {
        KeyError {
            path: String::new(),
            message: message.into(),
            missing: false,
        }
    }
}

impl KeyError {
    /// The error, named by its path below the table at `table`.
    pub fn at(&self, table: &str) -> String {
        if self.path.is_empty() {
            format!("{table}: {}", self.message)
        } else {
            format!("{table}.{}: {}", self.path, self.message)
        }
    }
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

/// `T` from `keys`, with the path of the first bad value.
fn read_keys<T: DeserializeOwned>(keys: &Map<String, Value>) -> Result<T, KeyError> {
    serde_path_to_error::deserialize(Value::Object(keys.clone())).map_err(|error| {
        let path = match error.path().to_string() {
            root if root == "." => String::new(),
            path => path,
        };
        let message = without_value(&error.inner().to_string());
        KeyError {
            missing: message.starts_with("missing field"),
            path,
            message,
        }
    })
}

/// Serde's message with the value it refuses taken out, so that a refusal
/// never prints a secret. A value of a source key can be one: a header, a
/// token, a URL with a password. The kind of the value and what the key
/// expects stay, because they say what to fix.
///
/// Serde writes `invalid type: string "s3cret", expected struct SecretKeys`
/// and `invalid value: integer `-1`, expected a u64`. A message with no value,
/// such as `missing field `arn``, or one that names a key rather than a value,
/// such as `unknown field `foldr``, comes back as it is: `hint` reads those.
fn without_value(message: &str) -> String {
    for prefix in ["invalid type: ", "invalid value: "] {
        let Some(rest) = message.strip_prefix(prefix) else {
            continue;
        };
        let Some((refused, expected)) = rest.split_once(", expected ") else {
            continue;
        };
        let Some((kind, _)) = refused.split_once(' ') else {
            continue;
        };
        return format!("{prefix}{kind}, expected {expected}");
    }
    message.to_string()
}

/// What a source name can be, as `check_mount_name` checks it: one folder of
/// ASCII letters, digits, `-`, `_`, and `.`.
fn source_name_schema() -> Value {
    json!({
        "pattern": "^[A-Za-z0-9._-]{1,255}$",
        "not": { "enum": [".", ".."] },
    })
}

/// The JSON schema of `T`.
fn schema_of<T: JsonSchema>() -> Value {
    schemars::schema_for!(T).to_value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MEMORY_ARN: &str =
        "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij";

    /// A refusal must not print the value it refuses: the value of a source key
    /// can be a secret, and the message goes to stderr, to the scrollback of a
    /// terminal, and to whatever captures it.
    #[test]
    fn a_refused_value_of_a_source_key_is_not_in_the_message() {
        const SECRET: &str = "s3cret-header-value";
        let text = format!(
            "version = 1\nmount_point = \"/tmp/m\"\n\
             [sources.mem]\nkind = \"agentcore-memory\"\narn = \"{MEMORY_ARN}\"\n\
             auth = {{ sigv4 = {{}} }}\nheaders = {{ X-T = \"{SECRET}\" }}\n"
        );

        let error = crate::load_config_str(&text, &Default::default())
            .expect_err("a literal header value is refused")
            .to_string();

        assert!(
            !error.contains(SECRET),
            "the refusal printed the value it refused:\n{error}"
        );
        // The key and what it expects still say what to fix.
        assert!(
            error.contains("headers.X-T") && error.contains("expected"),
            "the refusal should name the key and what it expects:\n{error}"
        );
    }

    #[test]
    fn each_kind_has_the_keys_that_every_source_has() {
        // Serde reads the whole table into the kind's struct, so the struct
        // must hold the keys that every source has.
        for kind in AnySourceConfig::KINDS {
            let schema = AnySourceConfig::schema(kind).unwrap();
            for key in crate::COMMON_KEYS {
                assert!(
                    schema["properties"].get(key).is_some(),
                    "{kind} has no `{key}`"
                );
            }
        }
    }

    #[test]
    fn each_kind_reads_its_table_and_only_a_memory_with_a_write_table_writes() {
        let read = |kind: &str, keys: Value| AnySourceConfig::read(kind, keys.as_object().unwrap());
        let gateway = || {
            json!({
                "gateway_url": "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp",
                "target": "t"
            })
        };
        for kind in AnySourceConfig::KINDS {
            assert!(AnySourceConfig::schema(kind).is_some(), "{kind}");
        }
        let signed = json!({ "sigv4": {} });
        let memory = read(
            "agentcore-memory",
            json!({ "arn": MEMORY_ARN, "auth": signed }),
        )
        .unwrap();
        assert!(!memory.writes(WriteBack::Trajectory));
        let writer = read(
            "agentcore-memory",
            json!({ "arn": MEMORY_ARN, "auth": signed, "write": { "trajectory": { "actor": "a" } } }),
        )
        .unwrap();
        assert!(writer.writes(WriteBack::Trajectory));
        for kind in ["gateway.web-search", "gateway.bedrock-knowledge-bases"] {
            let source = read(kind, gateway()).unwrap();
            assert_eq!(source.kind(), kind);
            assert!(!source.writes(WriteBack::Trajectory));
            let mut writing = gateway();
            writing["write"] = json!({ "trajectory": { "actor": "a" } });
            let refused = read(kind, writing).unwrap_err();
            assert!(
                refused.message.contains("unknown field `write`"),
                "{kind}: {refused}"
            );
        }
        let mut graph = gateway();
        graph["context_graph_id"] = json!("g");
        assert_eq!(
            read("gateway.aws-context", graph).unwrap().kind(),
            "gateway.aws-context"
        );
        let no_graph = read("gateway.aws-context", gateway()).unwrap_err();
        assert!(no_graph.missing, "{no_graph}");

        let outside = read(
            "agentcore-memory",
            json!({ "arn": MEMORY_ARN, "auth": signed, "namespaces": ["/team/*"], "prefetch": [{ "from": "/x/*" }] }),
        )
        .unwrap_err();
        assert!(
            outside.message.contains("prefetch[0].from"),
            "the kind's check runs: {outside}"
        );
    }

    #[test]
    fn a_source_has_a_destination_for_each_kind_that_it_writes_and_for_no_other() {
        let destinations = |kind: &str, keys: Value| {
            let config = AnySourceConfig::read(kind, keys.as_object().unwrap()).unwrap();
            WriteBack::ALL.map(|what| config.destination(what).is_some())
        };
        let memory = json!({
            "arn": MEMORY_ARN, "auth": { "sigv4": {} },
            "write": { "trajectory": { "actor": "alice" }, "notes": { "namespace": "/notes/alice/" } },
        });
        assert_eq!(destinations("agentcore-memory", memory), [true, true]);
        let plugin = json!({ "plugin": "notes", "write": { "trajectory": {} } });
        assert_eq!(destinations("plugin", plugin), [true, false]);
        let web = json!({
            "gateway_url": "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp",
            "target": "t",
        });
        assert_eq!(
            destinations("gateway.web-search", web),
            [false, false],
            "a kind that does not ingest writes nowhere"
        );
    }

    #[test]
    fn a_notes_write_on_a_kind_that_takes_no_notes_is_refused_with_the_name_of_the_key() {
        let notes = json!({ "notes": { "namespace": "/notes/alice/" } });
        let tables = [
            (
                "mcp",
                json!({ "url": "https://mcp.example.com/mcp", "write": notes }),
                "unknown field `write`",
            ),
            (
                "gateway.web-search",
                json!({
                    "gateway_url": "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp",
                    "target": "t",
                    "write": notes,
                }),
                "unknown field `write`",
            ),
            (
                "plugin",
                json!({ "command": ["p"], "write": notes }),
                "write.notes: unknown field `notes`",
            ),
        ];
        for (kind, table, wrong) in tables {
            let refused = AnySourceConfig::read(kind, table.as_object().unwrap()).unwrap_err();
            assert!(refused.to_string().contains(wrong), "{kind}: {refused}");
        }
        let memory = AnySourceConfig::read(
            "agentcore-memory",
            json!({ "arn": MEMORY_ARN, "auth": { "sigv4": {} }, "write": notes })
                .as_object()
                .unwrap(),
        );
        assert!(memory.is_ok(), "{memory:?}");
    }

    #[test]
    fn a_notes_namespace_with_a_template_variable_is_checked_on_its_bound_value() {
        let text = |notes: &str| {
            format!(
                "version = 1\nmount_point = \"/tmp/stash\"\n[sources.team]\n\
                 kind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\n\
                 auth = {{ sigv4 = {{}} }}\nwrite.notes.namespace = {notes:?}\n"
            )
        };
        let templated = text("/notes/${user}/");
        let read = |text: &str| crate::load_config_str(text, &Default::default());

        let bound = |value: &str| {
            let values = [("user".to_string(), value.to_string())].into();
            read(&crate::template::substitute(&templated, &values).unwrap())
        };
        let AnySourceConfig::AgentCoreMemory(alice) =
            bound("alice").unwrap().sources[0].config.clone()
        else {
            panic!("a memory source");
        };
        let notes = alice.write.notes;
        assert_eq!(
            notes.as_ref().map(|notes| notes.namespace.as_str()),
            Some("/notes/alice/")
        );
        let error = bound("a*b").unwrap_err().to_string();
        assert!(
            error.contains("\"/notes/a*b/\" is not a notes namespace"),
            "{error}"
        );
    }

    #[test]
    fn only_an_mcp_a_gateway_or_an_s3_kind_has_tools() {
        for kind in AnySourceConfig::KINDS {
            let tools = *kind == "mcp" || *kind == "s3" || kind.starts_with("gateway.");
            assert_eq!(AnySourceConfig::has_tools(kind), tools, "{kind}");
        }
        assert!(!AnySourceConfig::has_tools("no-such-kind"));
    }

    #[test]
    fn each_gateway_kind_refuses_an_endpoint_with_no_region() {
        let gateway_kinds = AnySourceConfig::KINDS
            .iter()
            .filter(|kind| kind.starts_with("gateway."));
        for kind in gateway_kinds {
            let mut table = json!({
                "gateway_url": "https://gw.example.com/mcp",
                "target": "t",
                "auth": { "sigv4": {} }
            });
            if *kind == "gateway.aws-context" {
                table["context_graph_id"] = json!("g");
            }
            let refused = AnySourceConfig::read(kind, table.as_object().unwrap()).unwrap_err();
            assert!(
                refused.message.contains("set `region`"),
                "{kind}: {refused}"
            );
            table["region"] = json!("us-east-1");
            assert!(
                AnySourceConfig::read(kind, table.as_object().unwrap()).is_ok(),
                "{kind}"
            );
        }
    }

    #[test]
    fn an_mcp_source_needs_a_url_or_a_command_signs_only_with_a_region_and_never_warms() {
        let read = |keys: Value| AnySourceConfig::read("mcp", keys.as_object().unwrap());
        let url = "https://mcp.example.com/mcp";

        let server = read(json!({ "url": url })).unwrap();
        assert_eq!(server.kind(), "mcp");
        assert!(!server.writes(WriteBack::Trajectory));
        assert!(
            !server.warms_from_workspace(),
            "the workspace's text never goes to a server that only lists its tools"
        );
        let unsigned = read(json!({ "url": url, "auth": { "bearer": { "env": "TOKEN" } } }));
        assert!(
            unsigned.is_ok(),
            "a bearer token signs nothing, so needs no region"
        );

        let signed = read(json!({ "url": url, "auth": { "sigv4": {} } })).unwrap_err();
        assert!(signed.message.contains("set `region`"), "{signed}");
        let target = read(json!({ "url": url, "target": "t" })).unwrap_err();
        assert!(
            target.message.contains("unknown field `target`"),
            "{target}"
        );
        let neither = read(json!({})).unwrap_err();
        assert!(
            neither.message.contains("`command` for a local one"),
            "{neither}"
        );
        let local = read(json!({ "command": "uvx", "args": ["mcp-server-git"] })).unwrap();
        assert_eq!(local.kind(), "mcp");
    }

    #[test]
    fn the_form_asks_for_auth_as_a_choice_of_variants_with_each_kinds_default() {
        use crate::schema::{Shape, fields};
        let auth = |kind: &str| {
            let schema = AnySourceConfig::schema(kind).unwrap();
            let field = fields(&schema)
                .into_iter()
                .find(|field| field.key == "auth")
                .unwrap();
            let Shape::Variants {
                variants,
                default,
                suggested,
            } = field.shape
            else {
                panic!(
                    "{kind}: auth is not a choice of variants: {:?}",
                    field.shape
                );
            };
            let names: Vec<String> = variants.into_iter().map(|variant| variant.name).collect();
            (names, default, suggested)
        };
        let every = ["sigv4", "bearer", "none"].map(String::from).to_vec();
        let none = Some("none".to_string());
        let sigv4 = Some("sigv4".to_string());
        assert_eq!(auth("mcp"), (every.clone(), none.clone(), None));
        assert_eq!(
            auth("gateway.web-search"),
            (every.clone(), none.clone(), sigv4.clone()),
            "a form suggests SigV4 to a Gateway, and no auth stays none"
        );
        assert_eq!(auth("agentcore-memory"), (every, none, sigv4));
    }

    #[test]
    fn the_shipped_example_configs_parse() {
        let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/configs");
        let mut read = 0;
        for entry in std::fs::read_dir(examples).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            crate::load_config_str(&text, &Default::default())
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            read += 1;
        }
        assert!(read >= 3, "each example is read");
    }

    #[test]
    fn the_full_example_has_each_kind() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/configs/config.full.toml"
        );
        let text = std::fs::read_to_string(path).unwrap();
        for kind in AnySourceConfig::KINDS {
            assert!(
                text.contains(&format!("kind = \"{kind}\"")),
                "the full example has no {kind} source"
            );
        }
        assert!(
            text.contains("[extraction]"),
            "the full example has no extraction table"
        );
    }
}
