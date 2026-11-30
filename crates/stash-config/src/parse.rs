//! Reading a config document. Serde reads it straight from the text into typed
//! tables, so a key that no table has, or a value of the wrong type, fails with
//! its line and column. `crate::types` then checks what the values mean
//! together, and builds the `MountConfig`.

use std::path::PathBuf;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Number, Value};
use stash_sync::Harness;

use crate::error::Result;
use crate::sources::UncheckedSource;
use crate::{CONFIG_VERSION, ConfigError, Extraction, MountConfig, TelemetryBlock};

#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    /// The mount point in effect, used as given in place of the authored one:
    /// the mount point that AgentCore Runtime derives from the session.
    pub mount_point: Option<PathBuf>,
}

/// A Stash config file. Serde reads each `[sources.<name>]` table as TOML, and
/// `sources::read_tables` then reads it by its `kind`, with the line of the
/// table.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Stash config")]
pub(crate) struct Document {
    /// The version of the config shape. It goes up with each breaking change,
    /// and Stash reads only its own version. `stash configure` writes it, and a
    /// file with no version reads as the current one.
    #[serde(default, rename = "version")]
    _version: Option<Version>,
    #[schemars(extend("pattern" = "^/"))]
    pub(crate) mount_point: Option<String>,
    /// Seconds after a fetch when a record is fetched again. 0 never fetches
    /// it again. A source's `refresh_interval_seconds` overrides it.
    #[schemars(extend("default" = crate::defaults::REFRESH_INTERVAL_SECONDS))]
    pub(crate) refresh_interval_seconds: Option<u64>,
    /// Seconds after its last write or read when a file leaves the mount. 0
    /// keeps each file. A source's `expiry_interval_seconds` overrides it.
    #[schemars(extend("default" = crate::defaults::EXPIRY_INTERVAL_SECONDS))]
    pub(crate) expiry_interval_seconds: Option<u64>,
    /// The most bytes that the cache holds. The minimum is 10 MB.
    #[schemars(extend("default" = crate::defaults::CACHE_MAX_BYTES))]
    #[schemars(range(min = crate::defaults::CACHE_MAX_BYTES_MIN))]
    pub(crate) cache_max_bytes: Option<u64>,
    #[serde(default)]
    pub(crate) telemetry: TelemetryBlock,
    /// The harnesses that `attach` installs hooks into, each one time.
    #[serde(default)]
    #[schemars(schema_with = "crate::types::harness::harnesses_schema")]
    pub(crate) harnesses: Vec<Harness>,
    pub(crate) extraction: Option<Extraction>,
    #[serde(default)]
    #[schemars(schema_with = "crate::sources::sources_schema")]
    pub(crate) sources: IndexMap<String, toml::Spanned<toml::Table>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(try_from = "i64")]
#[schemars(extend("const" = CONFIG_VERSION))]
struct Version;

impl TryFrom<i64> for Version {
    type Error = String;

    fn try_from(version: i64) -> std::result::Result<Self, String> {
        if version != CONFIG_VERSION {
            return Err(format!(
                "this Stash reads config version {CONFIG_VERSION}, got {version}"
            ));
        }
        Ok(Version)
    }
}

/// The JSON Schema of a config file, from the types that read it. The rules
/// between values that a schema cannot state stay in the code that builds a
/// [`MountConfig`].
pub fn document_schema() -> Value {
    schemars::schema_for!(Document).to_value()
}

/// A config document as a `Value` tree, for what reads the document whole: its
/// fingerprint, and its template variables. Empty input is an empty table.
pub(crate) fn parse_document(text: &str) -> Result<Value> {
    let table: toml::Table = toml::from_str(text)?;
    table_to_map(table).map(Value::Object)
}

/// `table` as JSON, as serde reads it: a datetime as its text.
pub(crate) fn table_to_map(table: toml::Table) -> Result<Map<String, Value>> {
    let mut map = Map::new();
    for (key, value) in table {
        map.insert(key, toml_to_value(value)?);
    }
    Ok(map)
}

/// A TOML datetime becomes the string it was written as. A float that is not
/// finite has no `Value` form, so it is an error.
fn toml_to_value(value: toml::Value) -> Result<Value> {
    Ok(match value {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::Number(i.into()),
        toml::Value::Float(f) => {
            Value::Number(Number::from_f64(f).ok_or_else(|| {
                ConfigError::validation(format!("a number must be finite, got {f}"))
            })?)
        }
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(toml_to_value)
                .collect::<Result<Vec<_>>>()?,
        ),
        toml::Value::Table(table) => Value::Object(table_to_map(table)?),
    })
}

/// Load and validate configuration from a TOML file with CLI overrides.
pub fn load_config(config_path: &str, overrides: &CliOverrides) -> Result<MountConfig> {
    let text = std::fs::read_to_string(config_path).map_err(|source| ConfigError::Io {
        path: config_path.to_string(),
        source,
    })?;
    load_config_str(&text, overrides)
}

/// The mount point declared in `text`, read without a full parse (and thus
/// without resolving templates) so it is available while the rest of the config
/// may still carry unbound `${...}`.
///
/// A mount point may not itself be templated: the daemon claims the directory
/// when the mount is created, so a `${...}` here — which would leave the
/// directory unknown until bind — is rejected. Returns the concrete path.
pub fn mount_point_of(text: &str) -> Result<PathBuf> {
    let document: toml::Table = toml::from_str(text)?;
    let mount_point = document
        .get("mount_point")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| ConfigError::validation("Required field missing: mount_point"))?;
    if mount_point.contains("${") {
        return Err(ConfigError::validation(format!(
            "mount_point must not contain a template variable, got {mount_point:?}; \
             the mount point must be concrete at create time"
        )));
    }
    crate::types::validate::check_mount_point(mount_point, "mount_point")
        .map_err(ConfigError::validation)?;
    Ok(PathBuf::from(mount_point))
}

/// The kind of the source `name` of the config `text`, as written, which can
/// be a template. `None` when the config has no such source, or its kind is a
/// variable.
pub fn kind_of(text: &str, name: &str) -> Option<String> {
    let document: toml::Table = toml::from_str(text).ok()?;
    let kind = document.get("sources")?.get(name)?.get("kind")?.as_str()?;
    (!crate::template::holds_variable(kind)).then(|| kind.to_string())
}

pub fn load_config_str(text: &str, overrides: &CliOverrides) -> Result<MountConfig> {
    let (document, sources) = read(text)?;
    crate::types::mount::build(document, sources, overrides.mount_point.clone())
}

/// `text`, read into its types: the document, and each source by its kind. A
/// key that its table does not have, or a value of the wrong type, fails here
/// with its line.
fn read(text: &str) -> Result<(Document, Vec<UncheckedSource>)> {
    let mut document: Document = toml::from_str(text)?;
    let sources = crate::sources::read_tables(text, std::mem::take(&mut document.sources))?;
    Ok((document, sources))
}

/// Read `text` into its types, and check nothing that the values mean
/// together: for an editor, which opens a file that is not finished yet.
pub fn read_document(text: &str) -> Result<()> {
    read(text).map(drop)
}

/// The mount point that `text` holds, as written. AgentCore Runtime replaces
/// it, so it is not checked. `text` can hold a template variable, so only the
/// TOML is read.
pub fn authored_mount_point(text: &str) -> Result<Option<String>> {
    let document: toml::Table = toml::from_str(text)?;
    Ok(document
        .get("mount_point")
        .and_then(toml::Value::as_str)
        .map(str::to_string))
}

/// `text` without `mount_point`: the config that AgentCore Runtime serves at a
/// mount point of its own. `text` can hold a template variable, so only the
/// TOML is read.
pub fn without_mount_point(text: &str) -> Result<String> {
    let mut document: toml::Table = toml::from_str(text)?;
    document.remove("mount_point");
    toml::to_string(&document)
        .map_err(|error| ConfigError::validation(format!("could not write the config: {error}")))
}

#[cfg(test)]
mod schema_tests {
    //! The published schema, and that it agrees with the parser.
    use super::*;
    use crate::test_support::minimal_config;

    const PUBLISHED: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schema/stash.schema.json"
    );

    const GATEWAY_URL: &str = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp";

    #[test]
    fn the_published_schema_matches_the_config_types() {
        let schema = format!(
            "{}\n",
            serde_json::to_string_pretty(&document_schema()).unwrap()
        );
        let published = std::fs::read_to_string(PUBLISHED).unwrap_or_default();
        if published != schema {
            // Written again here, so the next run passes and the diff shows the change.
            std::fs::write(PUBLISHED, &schema).unwrap();
            panic!(
                "schema/stash.schema.json did not match the config types; it is written again, so commit it"
            );
        }
    }

    /// The `team` memory of `minimal_config`, with `keys` in its table.
    fn memory(keys: &str) -> String {
        let base = minimal_config("");
        let base = match keys.contains("auth") {
            true => base.replace(crate::test_support::SIGNED, ""),
            false => base,
        };
        format!("{base}{keys}\n")
    }

    /// A config whose only source is `[sources.<name>]`, of `kind`.
    fn only(kind: &str, name: &str, keys: &str) -> String {
        format!(
            "version = 1\nmount_point = \"/tmp/stash\"\n\n[sources.{name}]\nkind = \"{kind}\"\n{keys}\n"
        )
    }

    /// A config whose only source is the MCP server `docs`, with `keys`.
    fn mcp(keys: &str) -> String {
        only("mcp", "docs", keys)
    }

    fn arn() -> String {
        format!("arn = \"{}\"", crate::test_support::MEMORY_ARN)
    }

    /// Configs that the schema and the parser both take. Each shipped example
    /// is one too.
    fn both_take() -> Vec<(&'static str, String)> {
        let token =
            format!("endpoint = \"{GATEWAY_URL}/memory\"\nauth = {{ bearer = {{ env = \"T\" }} }}");
        vec![
            (
                "a template",
                memory("write.trajectory.actor = \"${actor}\""),
            ),
            ("a memory token through a Gateway", memory(&token)),
            (
                "a local MCP server",
                mcp("command = \"npx\"\nargs = [\"-y\", \"docs\"]"),
            ),
            (
                "a remote MCP server",
                mcp("url = \"https://example.com/mcp\"\nauth = { bearer = { env = \"T\" } }"),
            ),
            (
                "a remote MCP server with a token file",
                mcp(
                    "url = \"https://example.com/mcp\"\nauth = { bearer = { file = \"/run/token\" } }",
                ),
            ),
            (
                "a local MCP server with an environment",
                mcp(
                    "command = \"npx\"\nenv = { LOG = \"info\", A = { from_env = \"B\" }, T = { file = \"/run/t\" } }",
                ),
            ),
            (
                "two harnesses",
                minimal_config("harnesses = [\"claude\", \"kiro\"]"),
            ),
            (
                "note requests",
                minimal_config("extraction = { enabled = true }"),
            ),
            (
                "a collector with a header credential",
                minimal_config(
                    "\n[telemetry.export]\nendpoint = \"https://c.example\"\n\
                     auth = { header = { name = \"x-api-key\", env = \"K\" } }",
                ),
            ),
        ]
    }

    /// Configs that the schema and the parser both refuse.
    fn both_refuse() -> Vec<(&'static str, String)> {
        let web = format!("gateway_url = \"{GATEWAY_URL}\"\ntarget = \"a/b\"");
        let no_sigv4 = format!(
            "endpoint = \"{GATEWAY_URL}/memory\"\nauth = {{ none = {{}} }}\nregion = \"us-east-1\""
        );
        vec![
            ("an unknown key", minimal_config("mount = 1")),
            ("a local table", minimal_config("[local]")),
            ("an unknown kind", only("agentcore-memry", "team", &arn())),
            (
                "a name with a space",
                only("agentcore-memory", "\"team a\"", &arn()),
            ),
            ("the name ..", only("agentcore-memory", "\"..\"", &arn())),
            (
                "a relative mount point",
                minimal_config("").replace("/tmp/stash", "stash"),
            ),
            (
                "a negative cache TTL",
                minimal_config("refresh_interval_seconds = -1"),
            ),
            (
                "a negative source TTL",
                memory("refresh_interval_seconds = -1"),
            ),
            (
                "an unknown harness",
                minimal_config("harnesses = [\"vscode\"]"),
            ),
            ("a blank actor", memory("write.trajectory.actor = \" \"")),
            ("a region in capitals", memory("region = \"US-EAST-1\"")),
            (
                "a target with a slash",
                only("gateway.web-search", "web", &web),
            ),
            ("a memory with no ARN", only("agentcore-memory", "team", "")),
            ("an MCP server with no url or command", mcp("")),
            (
                "an MCP server with a url and a command",
                mcp("url = \"https://example.com/mcp\"\ncommand = \"npx\""),
            ),
            (
                "a local MCP server with a token",
                mcp("command = \"npx\"\nauth = { bearer = { env = \"T\" } }"),
            ),
            (
                "a memory token with no endpoint",
                memory("auth = { bearer = { env = \"T\" } }"),
            ),
            ("a memory region with no SigV4", memory(&no_sigv4)),
            (
                "a token from a variable and a file",
                mcp(
                    "url = \"https://example.com/mcp\"\nauth = { bearer = { env = \"T\", file = \"/run/t\" } }",
                ),
            ),
            (
                "a relative token file",
                mcp("url = \"https://example.com/mcp\"\nauth = { bearer = { file = \"run/t\" } }"),
            ),
            (
                "an environment for a remote MCP server",
                mcp("url = \"https://example.com/mcp\"\nenv = { LOG = \"info\" }"),
            ),
            (
                "a collector header with no env or file",
                minimal_config(
                    "\n[telemetry.export]\nendpoint = \"https://c.example\"\n\
                     auth = { header = { name = \"x-api-key\" } }",
                ),
            ),
            (
                "a collector header with an env and a file",
                minimal_config(
                    "\n[telemetry.export]\nendpoint = \"https://c.example\"\n\
                     auth = { header = { name = \"x-api-key\", env = \"K\", file = \"/run/k\" } }",
                ),
            ),
            (
                "a collector with no endpoint",
                minimal_config("\n[telemetry.export]\ntimeout_seconds = 5"),
            ),
            (
                "a collector with a token in the config",
                minimal_config(
                    "\n[telemetry.export]\nendpoint = \"https://c.example\"\n\
                     auth = { bearer = { token = \"x\" } }",
                ),
            ),
        ]
    }

    /// Configs that the schema takes and the parser refuses: the rules that
    /// only code can check.
    fn only_code_refuses() -> Vec<(&'static str, String)> {
        vec![
            (
                "a prefetch outside the namespaces",
                memory(
                    "namespaces = [\"/actor/alice/*\"]\nprefetch = [{ from = \"/actor/bob/*\" }]",
                ),
            ),
            (
                "a token to the Memory API",
                memory(
                    "endpoint = \"https://bedrock-agentcore.us-east-1.amazonaws.com\"\nauth = { bearer = { env = \"T\" } }",
                ),
            ),
            (
                "no mount point",
                only("agentcore-memory", "team", &arn())
                    .replace("mount_point = \"/tmp/stash\"\n", ""),
            ),
            (
                "a collector header of one hop",
                minimal_config(
                    "\n[telemetry.export]\nendpoint = \"https://c.example\"\n\
                     auth = { header = { name = \"connection\", env = \"K\" } }",
                ),
            ),
            (
                "a collector over plain http",
                minimal_config("\n[telemetry.export]\nendpoint = \"http://collector.example\""),
            ),
        ]
    }

    #[test]
    fn the_schema_accepts_and_refuses_what_the_parser_does() {
        let validator = jsonschema::validator_for(&document_schema()).unwrap();
        let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/configs");
        let shipped = std::fs::read_dir(examples).unwrap().map(|entry| {
            let path = entry.unwrap().path();
            ("a shipped example", std::fs::read_to_string(path).unwrap())
        });
        let cases = both_take()
            .into_iter()
            .chain(shipped)
            .map(|(name, text)| (name, text, true, true))
            .chain(
                both_refuse()
                    .into_iter()
                    .map(|(name, text)| (name, text, false, false)),
            )
            .chain(
                only_code_refuses()
                    .into_iter()
                    .map(|(name, text)| (name, text, true, false)),
            );
        for (name, text, schema_takes, parser_takes) in cases {
            let document = parse_document(&text).unwrap_or_else(|error| panic!("{name}: {error}"));
            let errors: Vec<String> = validator
                .iter_errors(&document)
                .map(|error| error.to_string())
                .collect();
            assert_eq!(
                errors.is_empty(),
                schema_takes,
                "{name}: the schema gives {errors:?}\n{text}"
            );
            let parsed = load_config_str(&text, &CliOverrides::default());
            assert_eq!(
                parsed.is_ok(),
                parser_takes,
                "{name}: the parser gives {:?}\n{text}",
                parsed.err()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::minimal_config;
    use crate::types::validate::is_absolute;
    use std::path::Path;

    #[test]
    fn a_config_with_no_version_reads_as_the_current_version() {
        let text = minimal_config("").replace("version = 1\n", "");
        assert!(!text.contains("version"), "{text}");
        let config = load_config_str(&text, &CliOverrides::default()).unwrap();
        assert_eq!(config.sources.len(), 1);
        assert_eq!(mount_point_of(&text).unwrap(), Path::new("/tmp/stash"));
        read_document(&text).unwrap();
    }

    #[test]
    fn a_version_other_than_the_current_one_is_refused_at_its_line() {
        let other = CONFIG_VERSION + 1;
        for (version, expected) in [
            (
                other.to_string(),
                format!("this Stash reads config version {CONFIG_VERSION}, got {other}"),
            ),
            (
                "\"1\"".to_string(),
                "invalid type: string \"1\"".to_string(),
            ),
        ] {
            let document =
                minimal_config("").replace("version = 1", &format!("version = {version}"));
            let error = load_config_str(&document, &CliOverrides::default()).unwrap_err();
            assert!(matches!(error, ConfigError::Toml(_)), "{version}: {error}");
            let error = error.to_string();
            assert!(error.contains(&expected), "{version}: {error}");
            assert!(error.contains("line 1"), "{version}: {error}");
        }
    }

    #[test]
    fn load_config_reads_and_parses_a_file() {
        let path = std::env::temp_dir().join(format!(
            "stash-config-parse-{}-{}.toml",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, minimal_config("")).expect("test config should be writable");

        let config = load_config(
            path.to_str().expect("temporary path should be UTF-8"),
            &CliOverrides::default(),
        )
        .expect("test config should parse");

        std::fs::remove_file(&path).expect("test config should be removable");
        assert_eq!(config.mount_point, Path::new("/tmp/stash"));
    }

    #[test]
    fn load_config_preserves_the_path_on_io_errors() {
        let path = std::env::temp_dir()
            .join(format!(
                "stash-config-missing-{}-{}",
                std::process::id(),
                line!()
            ))
            .join("config.toml");
        let path = path.to_str().expect("temporary path should be UTF-8");

        let error = load_config(path, &CliOverrides::default()).unwrap_err();

        match error {
            ConfigError::Io {
                path: error_path,
                source,
            } => {
                assert_eq!(error_path, path);
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected I/O error, got {other}"),
        }
    }

    #[test]
    fn malformed_toml_is_reported_as_a_toml_error() {
        let error = load_config_str("version = [", &CliOverrides::default()).unwrap_err();

        assert!(matches!(error, ConfigError::Toml(_)));
        assert!(
            error
                .to_string()
                .starts_with("invalid configuration file: TOML parse error at line 1"),
            "{error}"
        );
    }

    #[test]
    fn a_document_that_is_not_a_table_is_malformed_toml() {
        // A TOML document is always a table, so a bare array or scalar at the
        // root cannot parse; it is a TOML error and not a validation error.
        for document in [r#"["one", "two"]"#, r#""context""#, "42"] {
            let error = load_config_str(document, &CliOverrides::default()).unwrap_err();
            assert!(matches!(error, ConfigError::Toml(_)), "{document}: {error}");
        }
    }

    #[test]
    fn a_non_finite_number_is_refused_at_its_line() {
        for spelling in ["inf", "-inf", "nan"] {
            let document = minimal_config(&format!("refresh_interval_seconds = {spelling}"));
            let error = load_config_str(&document, &CliOverrides::default()).unwrap_err();
            let error = error.to_string();
            assert!(
                error.contains("invalid type: floating point"),
                "{spelling}: {error}"
            );
            assert!(error.contains("line 3"), "{spelling}: {error}");
        }
    }

    #[test]
    fn unknown_root_keys_are_rejected() {
        let document = format!("unexpected = true\n{}", minimal_config(""));
        let error = load_config_str(&document, &CliOverrides::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unknown field `unexpected`, expected one of `version`"),
            "{error}"
        );
        assert!(error.contains("line 1"), "{error}");
    }

    #[test]
    fn mount_points_use_platform_absolute_path_rules() {
        assert!(is_absolute("/tmp/stash"));
        assert!(!is_absolute("tmp/stash"));
        assert!(!is_absolute(""));
    }
}
