//! The config values that more than one kind uses.

use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process_group};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use stash_path::{BackendDirPath, NamespaceScope};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use url::Url;

use crate::FilterOp;

/// The region that a Gateway on a host that names none signs for: a loopback
/// host, as in a test.
const LOOPBACK_REGION: &str = "us-east-1";

/// The longest that a [`SecretCommand`] runs.
const SECRET_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Text that is not empty or only spaces.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(extend("pattern" = "\\S"))]
pub struct NonBlank(String);

impl NonBlank {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NonBlank {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        if text.trim().is_empty() {
            return Err("must not be empty".to_string());
        }
        Ok(NonBlank(text))
    }
}

impl From<NonBlank> for String {
    fn from(text: NonBlank) -> Self {
        text.0
    }
}

impl Deref for NonBlank {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NonBlank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for NonBlank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// An AWS region, for example `us-east-1`: lowercase letters, digits, and `-`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(extend("pattern" = "^[a-z0-9-]+$"))]
pub struct Region(String);

impl Region {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The region that `host` names: a Gateway's
    /// `<id>.gateway.bedrock-agentcore.<region>.amazonaws.com`, the Memory API's
    /// `bedrock-agentcore.<region>.amazonaws.com`, or a loopback host, as in a
    /// test, which names `us-east-1`.
    pub fn of_host(host: &str) -> Option<Region> {
        if crate::rest::is_loopback(host) {
            return Some(Region(LOOPBACK_REGION.to_string()));
        }
        if !(host.ends_with(".amazonaws.com") || host.ends_with(".amazonaws.com.cn")) {
            return None;
        }
        let labels: Vec<&str> = host.split('.').collect();
        let named = match labels.as_slice() {
            ["bedrock-agentcore", region, ..] => Some(*region),
            _ => labels.windows(3).find_map(|window| match window {
                ["gateway", "bedrock-agentcore", region] => Some(*region),
                _ => None,
            }),
        };
        Region::try_from(named?.to_string()).ok()
    }
}

impl TryFrom<String> for Region {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !valid {
            return Err(format!(
                "{name:?} is not a region, which is lowercase letters, digits, and '-', \
                 for example us-east-1"
            ));
        }
        Ok(Region(name))
    }
}

impl From<Region> for String {
    fn from(region: Region) -> Self {
        region.0
    }
}

impl Deref for Region {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// The name of a connector target on a Gateway, for example `web-search-tool`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(extend("pattern" = "^[^\\s/?#]+$"))]
pub struct Target(String);

impl TryFrom<String> for Target {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        if name.trim().is_empty() {
            return Err("must name the connector target".to_string());
        }
        if name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#'))
        {
            return Err("must be one target name, without spaces, '/', '?', or '#'".to_string());
        }
        Ok(Target(name))
    }
}

impl From<Target> for String {
    fn from(target: Target) -> Self {
        target.0
    }
}

impl Deref for Target {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// AWS credentials: the default chain of the host, or one named profile and
/// nothing else.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AwsCredentials {
    /// The profile in the AWS config files to sign with, and only it: never
    /// environment keys or instance metadata. With no profile, the default
    /// credential chain of the host signs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "AWS profile")]
    pub profile: Option<NonBlank>,
}

/// How each request to an endpoint is authorized.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointAuth {
    /// SigV4 for the `bedrock-agentcore` service, with AWS credentials.
    #[serde(rename = "sigv4")]
    SigV4(AwsCredentials),
    /// A bearer token, read from an environment variable or a file on each
    /// request.
    Bearer(Secret),
    /// No credential, for a server that needs none.
    // A table, `{ none = {} }`, as each other variant is, so that the form asks
    // for `auth` as one choice of variants.
    #[serde(rename = "none")]
    Anonymous {},
}

/// A source with no `auth` sends no credential, so that each identity that a
/// source signs as is one that its config names.
impl Default for EndpointAuth {
    fn default() -> Self {
        EndpointAuth::Anonymous {}
    }
}

/// Where a credential comes from: exactly one of `env` and `file`. A source's
/// `bearer` and the `[telemetry.export]` credential both use it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "SecretKeys", into = "SecretKeys")]
pub enum Secret {
    Env(NonBlank),
    File(SecretFile),
}

/// The keys of a `bearer` table, as a config spells them.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("minProperties" = 1, "maxProperties" = 1))]
struct SecretKeys {
    /// The environment variable that holds the value. The daemon reads its
    /// own environment, so a new value needs a daemon restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Token variable")]
    env: Option<NonBlank>,
    /// The file that holds the value. A value that expires belongs here: the
    /// daemon reads the file on each use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Token file")]
    file: Option<SecretFile>,
}

impl TryFrom<SecretKeys> for Secret {
    type Error = String;

    fn try_from(keys: SecretKeys) -> Result<Self, String> {
        Secret::one_of(keys.env, keys.file)
    }
}

impl Secret {
    /// The secret that a table names with its `env` and `file` keys, for a
    /// table that has other keys too, such as a header's `name`.
    pub fn one_of(env: Option<NonBlank>, file: Option<SecretFile>) -> Result<Self, String> {
        match (env, file) {
            (Some(env), None) => Ok(Secret::Env(env)),
            (None, Some(file)) => Ok(Secret::File(file)),
            // "missing field" marks a key that is not answered yet, so that
            // `stash configure` can ask for it.
            (None, None) => Err("missing field `env` or `file`".to_string()),
            (Some(_), Some(_)) => Err("set `env` or `file`, not both".to_string()),
        }
    }

    /// The value now, with the spaces and line ends around it removed. A
    /// variable that is not set and a file that cannot be read are errors that
    /// name what is missing.
    pub fn read(&self) -> Result<String, String> {
        match self {
            Secret::Env(variable) => match std::env::var(variable.as_str()) {
                Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
                Ok(_) => Err(format!("{variable} is empty")),
                Err(_) => Err(format!(
                    "{variable} is not set in the environment of the daemon, which is \
                     fixed when the daemon starts"
                )),
            },
            Secret::File(file) => file.read(),
        }
    }
}

impl From<Secret> for SecretKeys {
    fn from(token: Secret) -> Self {
        match token {
            Secret::Env(env) => SecretKeys {
                env: Some(env),
                file: None,
            },
            Secret::File(file) => SecretKeys {
                env: None,
                file: Some(file),
            },
        }
    }
}

/// The absolute path of a file that holds one secret. Stash does not
/// expand `~`, as for the mount point.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(extend("pattern" = "^/[^~]*$"))]
pub struct SecretFile(String);

impl SecretFile {
    /// The contents with the spaces and line ends around them removed. A file
    /// that is missing, unreadable, or empty is a transient error, because a
    /// refresher can write it later.
    pub fn read(&self) -> Result<String, String> {
        let text = std::fs::read_to_string(&self.0)
            .map_err(|error| format!("{} cannot be read: {error}", self.0))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(format!("{} is empty", self.0));
        }
        Ok(text.to_string())
    }
}

impl TryFrom<String> for SecretFile {
    type Error = String;

    fn try_from(path: String) -> Result<Self, String> {
        if !std::path::Path::new(&path).is_absolute() || path.contains('~') {
            return Err(format!(
                "must be an absolute path with no ~ in it; Stash does not expand ~ or \
                 resolve a relative path, got: {path}"
            ));
        }
        Ok(SecretFile(path))
    }
}

impl From<SecretFile> for String {
    fn from(file: SecretFile) -> Self {
        file.0
    }
}

impl fmt::Display for SecretFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Headers that each request to an endpoint carries, by lowercase name, each
/// with its value from `env` or `file`, read on each request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(
    try_from = "std::collections::BTreeMap<String, Secret>",
    into = "std::collections::BTreeMap<String, Secret>"
)]
pub struct Headers(std::collections::BTreeMap<String, Secret>);

/// Headers that a source's request sets for itself: `auth` owns
/// `authorization`, the MCP client owns its session, and SigV4 signs `x-amz-*`.
/// `a_configured_header_is_never_one_that_a_source_request_sends` keeps the
/// list whole.
const SOURCE_SETS: [&str; 5] = [
    "authorization",
    "accept",
    "user-agent",
    "mcp-session-id",
    "mcp-protocol-version",
];

impl Headers {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Secret)> {
        self.0.iter().map(|(name, value)| (name.as_str(), value))
    }
}

impl TryFrom<std::collections::BTreeMap<String, Secret>> for Headers {
    type Error = String;

    fn try_from(written: std::collections::BTreeMap<String, Secret>) -> Result<Self, String> {
        let mut headers = std::collections::BTreeMap::new();
        for (name, value) in written {
            check_header_name(&name).map_err(|error| format!("headers: {error}"))?;
            let lower = name.to_ascii_lowercase();
            if SOURCE_SETS.contains(&lower.as_str()) || lower.starts_with("x-amz-") {
                return Err(format!(
                    "headers: cannot be {name:?}: the request sets it; use `auth` for a credential"
                ));
            }
            if headers.insert(lower, value).is_some() {
                return Err(format!(
                    "headers: {name:?} is named twice; a header name ignores case"
                ));
            }
        }
        Ok(Headers(headers))
    }
}

impl From<Headers> for std::collections::BTreeMap<String, Secret> {
    fn from(headers: Headers) -> Self {
        headers.0
    }
}

/// An HTTP header name that may carry a configured value: a token, and not a
/// header that the client sets for itself or that describes one hop of the
/// connection.
pub fn check_header_name(name: &str) -> Result<(), String> {
    let token = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !token {
        return Err(format!("must be an HTTP header name, got {name:?}"));
    }
    let lower = name.to_ascii_lowercase();
    let refused = [
        "content-type",
        "content-length",
        "content-encoding",
        "host",
        "transfer-encoding",
        "connection",
        "te",
        "upgrade",
        "keep-alive",
    ];
    if refused.contains(&lower.as_str()) || lower.starts_with("proxy-") {
        return Err(format!("cannot be {name:?}: the client sets it"));
    }
    Ok(())
}

impl fmt::Debug for SecretFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// A program and its arguments that print one secret, such as a password
/// manager's `op read`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
#[schemars(extend("minItems" = 1))]
pub struct SecretCommand(Vec<String>);

impl SecretCommand {
    /// What the program prints, with the spaces and line ends around it
    /// removed. A program that fails, prints nothing, or runs longer than
    /// `SECRET_COMMAND_TIMEOUT` is an error, and the error never holds what the
    /// program printed.
    pub async fn read(&self) -> Result<String, String> {
        self.read_within(SECRET_COMMAND_TIMEOUT).await
    }

    async fn read_within(&self, timeout: Duration) -> Result<String, String> {
        let Some((program, args)) = self.0.split_first() else {
            return Err("the command is empty".to_string());
        };
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0)
            .spawn()
            .map_err(|error| format!("could not run {program}: {error}"))?;
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("could not read what {program} prints"))?;
        let mut bytes = Vec::new();
        // The output ends when each process that holds it ends, which can be
        // a process that the program started and left running.
        let finished = tokio::time::timeout(timeout, async {
            stdout.read_to_end(&mut bytes).await?;
            child.wait().await
        })
        .await;
        let status = match finished {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                return Err(format!("could not read what {program} printed: {error}"));
            }
            Err(_) => {
                // Before the drop of `child`, so that the group cannot yet
                // belong to another process.
                if let Some(group) = group {
                    let _ = kill_process_group(group, Signal::KILL);
                }
                return Err(format!(
                    "{program} did not finish within {} s",
                    timeout.as_secs()
                ));
            }
        };
        if !status.success() {
            return Err(format!("{program} failed: {status}"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{program} printed text that is not UTF-8"))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(format!("{program} printed nothing"));
        }
        Ok(text.to_string())
    }
}

impl TryFrom<Vec<String>> for SecretCommand {
    type Error = String;

    fn try_from(command: Vec<String>) -> Result<Self, String> {
        if command
            .first()
            .is_none_or(|program| program.trim().is_empty())
        {
            return Err("the first part of a command is its program, and it is empty".to_string());
        }
        Ok(SecretCommand(command))
    }
}

impl From<SecretCommand> for Vec<String> {
    fn from(command: SecretCommand) -> Self {
        command.0
    }
}

impl fmt::Debug for SecretCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// One value of a local server's environment: a literal, a variable of the
/// daemon's environment, the contents of a file, or what a program prints. A
/// value is resolved each time the server starts.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EnvValue {
    Text(String),
    From(EnvSource),
}

/// Where an `EnvValue` that is not a literal comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum EnvSource {
    /// A variable of the daemon's environment.
    FromEnv(NonBlank),
    /// A file, for a secret that a refresher writes.
    File(SecretFile),
    /// What a program prints, for a secret that a password manager holds.
    Command(SecretCommand),
}

impl EnvValue {
    /// The value now. A variable that is not set and a file that cannot be
    /// read are errors that name what is missing.
    pub async fn resolve(&self) -> Result<String, String> {
        match self {
            EnvValue::Text(text) => Ok(text.clone()),
            EnvValue::From(EnvSource::FromEnv(name)) => std::env::var(name.as_str())
                .map_err(|_| format!("{name} is not set in the daemon's environment")),
            EnvValue::From(EnvSource::File(file)) => file.read(),
            EnvValue::From(EnvSource::Command(command)) => command.read().await,
        }
    }
}

/// One endpoint: its URL, the region that SigV4 signs for, its auth, and the
/// headers that each request carries.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Endpoint {
    url: String,
    region: Option<String>,
    auth: EndpointAuth,
    headers: Headers,
}

/// Whether `auth` is the default, which a config does not write.
pub fn is_default_auth(auth: &EndpointAuth) -> bool {
    *auth == EndpointAuth::default()
}

impl Endpoint {
    /// Fails for a URL that does not parse, and for SigV4 on a host that names
    /// no region when `region` is `None`.
    pub fn new(url: &str, region: Option<&str>, auth: EndpointAuth) -> Result<Self, String> {
        let parsed = Url::parse(url).map_err(|error| format!("{url:?} is not a URL: {error}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("{url:?} has no host"))?;
        let resolved = region
            .map(str::to_string)
            .or_else(|| Region::of_host(host).map(String::from));
        if resolved.is_none() && matches!(auth, EndpointAuth::SigV4(_)) {
            return Err(format!(
                "set `region`, because the host {host:?} names no region for SigV4 to sign for"
            ));
        }
        Ok(Endpoint {
            url: url.to_string(),
            region: resolved,
            auth,
            headers: Headers::default(),
        })
    }

    /// The endpoint of a Gateway source. An AgentCore Gateway serves MCP at
    /// `/mcp`, so a URL with no path fails, and the error gives the URL to use.
    pub fn gateway(url: &str, region: Option<&str>, auth: EndpointAuth) -> Result<Self, String> {
        let endpoint = Endpoint::new(url, region, auth)?;
        if let Ok(mut fixed) = Url::parse(url)
            && fixed.path() == "/"
        {
            fixed.set_path("/mcp");
            return Err(format!(
                "gateway_url {url:?} has no path; an AgentCore Gateway serves MCP at /mcp, \
                 so use \"{fixed}\""
            ));
        }
        Ok(endpoint)
    }

    #[must_use]
    pub fn with_headers(mut self, headers: Headers) -> Self {
        self.headers = headers;
        self
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// The region that SigV4 signs for. `None` only when the auth is not SigV4.
    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    pub fn auth(&self) -> &EndpointAuth {
        &self.auth
    }

    pub fn headers(&self) -> &Headers {
        &self.headers
    }
}

/// The keys of a Gateway source's table, which [`source_config!`] adds to a
/// kind's config with the family `gateway`.
pub trait GatewayKeys {
    /// The endpoint, checked: the URL parses, and its host names a region or
    /// the table sets `region`.
    fn endpoint(&self) -> Result<Endpoint, String>;
    fn target(&self) -> &Target;
    fn protocol_version(&self) -> Option<&str>;
}

/// A config with the keys that each memory kind has, `write` and `prefetch`,
/// which [`source_config!`] makes with the family `memory`. `sources!` checks
/// that each kind marked `memory` has such a config.
pub trait MemoryKeys {}

/// What a memory source writes back. Each table that is there turns its write
/// on: `write.trajectory.actor = "alice"`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryWrite {
    /// Write the trajectory of the agent, its turns and tool calls, back to
    /// this source. With none, no turn goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Write trajectory")]
    pub trajectory: Option<WriteTrajectory>,
    /// Keep a copy of each note in this source. With none, no note goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Write notes")]
    pub notes: Option<WriteNotes>,
}

impl MemoryWrite {
    pub fn is_empty(&self) -> bool {
        self.trajectory.is_none() && self.notes.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteTrajectory {
    /// The actor that each turn goes as, for example `alice`.
    #[schemars(title = "Actor")]
    pub actor: NonBlank,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteNotes {
    /// The namespace of each copy, for example `/notes/alice/`.
    #[schemars(title = "Namespace")]
    pub namespace: NoteNamespace,
}

const MAX_NOTE_NAMESPACE_CHARS: usize = 1024;

/// Parts of letters, digits, `-`, `_`, and `:`, each one after a `/`, and a
/// last `/`, for example `/notes/alice/`. A part does not start or end with
/// `:`, or hold `::`. A config can write a part as a `${name}` template
/// variable, and `bind` checks its value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(extend(
    "pattern" = r"^/(([A-Za-z0-9_-]|\$\{[A-Za-z0-9_-]+\})+(:([A-Za-z0-9_-]|\$\{[A-Za-z0-9_-]+\})+)*/)+$"
))]
pub struct NoteNamespace(String);

impl NoteNamespace {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NoteNamespace {
    type Error = String;

    fn try_from(written: String) -> Result<Self, String> {
        let refused = || {
            format!(
                "{written:?} is not a notes namespace, which looks like /notes/alice/: parts of \
                 letters, digits, '-', '_', and ':', each one after a '/', and a last '/'"
            )
        };
        let one = Namespace::try_from(written.clone()).map_err(|_| refused())?;
        let exact = matches!(&*one, NamespaceScope::Exact(path) if !path.is_root());
        // The write API takes fewer characters in a namespace than a folder name holds.
        let characters = written
            .split('/')
            .filter(|part| !part.is_empty())
            .all(|part| {
                part.split(':')
                    .all(|word| !word.is_empty() && word.chars().all(is_word_char))
            });
        if !(exact && characters && written.starts_with('/') && written.ends_with('/')) {
            return Err(refused());
        }
        if written.chars().count() > MAX_NOTE_NAMESPACE_CHARS {
            return Err(format!(
                "a notes namespace has at most {MAX_NOTE_NAMESPACE_CHARS} characters"
            ));
        }
        Ok(NoteNamespace(written))
    }
}

impl From<NoteNamespace> for String {
    fn from(namespace: NoteNamespace) -> Self {
        namespace.0
    }
}

/// A character of a part of a notes namespace.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

/// A namespace as a config writes it: `/actor/alice/*` is that namespace and
/// each one below it, `/actor/alice` is that namespace only, and `/*` is the
/// whole memory.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct Namespace(NamespaceScope);

impl TryFrom<String> for Namespace {
    type Error = String;

    fn try_from(written: String) -> Result<Self, String> {
        let trimmed = written.trim();
        if trimmed.contains("//") {
            return Err(format!("{written:?} has an empty part between two '/'"));
        }
        let (path, below) = match trimmed.strip_suffix("/*") {
            Some(path) => (path, true),
            None => (trimmed, false),
        };
        if path.contains('*') {
            return Err(format!("{written:?} has a '*' that is not a last '/*'"));
        }
        let path = path.strip_prefix('/').unwrap_or(path);
        let path = path.strip_suffix('/').unwrap_or(path);
        let path = BackendDirPath::parse(path).map_err(|error| format!("{written:?}: {error}"))?;
        Ok(Namespace(if below {
            NamespaceScope::subtree(path)
        } else {
            NamespaceScope::exact(path)
        }))
    }
}

impl From<NamespaceScope> for Namespace {
    fn from(scope: NamespaceScope) -> Self {
        Namespace(scope)
    }
}

impl From<Namespace> for String {
    fn from(namespace: Namespace) -> Self {
        namespace.0.to_string()
    }
}

impl Deref for Namespace {
    type Target = NamespaceScope;

    fn deref(&self) -> &NamespaceScope {
        &self.0
    }
}

impl fmt::Debug for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What to load from one namespace when the mount starts: a search when it has
/// a query, or else a listing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    /// The namespace to load from: one of the source's namespaces, or one below.
    #[schemars(title = "From")]
    pub from: Namespace,
    /// The search to run. With no query, the namespace is listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Query")]
    pub query: Option<NonBlank>,
    /// The most records to load. With no limit, a listing loads every record
    /// that matches, and a search loads 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Limit")]
    pub limit: Option<NonZeroUsize>,
    /// Conditions on each record, which the service applies.
    #[serde(default, rename = "where", skip_serializing_if = "Vec::is_empty")]
    #[schemars(title = "Condition")]
    pub filters: Vec<Predicate>,
}

/// One condition on a record: `field op value`, for example
/// `{ field = "createdAt", op = "gt", value = "now-30d" }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Predicate {
    /// The attribute to compare. Only `createdAt` can be filtered.
    #[schemars(title = "Field")]
    pub field: Field,
    /// The comparison: `gt`, `gte`, `lt`, `lte`, or `eq`.
    #[schemars(title = "Comparison")]
    pub op: FilterOp,
    /// A time: `now-<N>d`, `now-<N>h`, or `now-<N>m` before the mount starts,
    /// or an RFC 3339 time.
    #[schemars(title = "Value")]
    pub value: When,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Field {
    #[serde(rename = "createdAt")]
    CreatedAt,
}

/// A time in a predicate, as written.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct When {
    written: String,
    at: Moment,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Moment {
    /// This many seconds before now.
    Ago(i64),
    /// Unix seconds.
    At(i64),
}

impl When {
    /// Unix seconds. A relative time is resolved against now, so a long-lived
    /// mount loads the same window each time that it starts.
    pub fn unix_secs(&self) -> i64 {
        match self.at {
            Moment::At(secs) => secs,
            Moment::Ago(secs) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| {
                        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                    });
                now.saturating_sub(secs)
            }
        }
    }
}

impl TryFrom<String> for When {
    type Error = String;

    fn try_from(written: String) -> Result<Self, String> {
        let trimmed = written.trim();
        let at = match trimmed.strip_prefix("now-") {
            Some(window) => Moment::Ago(window_secs(window)?),
            None => Moment::At(
                OffsetDateTime::parse(trimmed, &Rfc3339)
                    .map_err(|error| {
                        format!(
                            "{written:?} is not now-<N>d, now-<N>h, now-<N>m, or an RFC 3339 \
                             time: {error}"
                        )
                    })?
                    .unix_timestamp(),
            ),
        };
        Ok(When { written, at })
    }
}

/// The seconds in `<N>d`, `<N>h`, or `<N>m`. `N` must be positive, because a
/// window of no time matches nothing.
fn window_secs(window: &str) -> Result<i64, String> {
    let (count, unit) = if let Some(days) = window.strip_suffix('d') {
        (days, 86_400)
    } else if let Some(hours) = window.strip_suffix('h') {
        (hours, 3_600)
    } else if let Some(minutes) = window.strip_suffix('m') {
        (minutes, 60)
    } else {
        return Err(format!(
            "the window {window:?} must end in d, h, or m, for example now-7d"
        ));
    };
    let count: i64 = count
        .parse()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| format!("the window {window:?} must be a positive whole number"))?;
    count
        .checked_mul(unit)
        .ok_or_else(|| format!("the window {window:?} is too large"))
}

impl From<When> for String {
    fn from(when: When) -> Self {
        when.written
    }
}

impl fmt::Debug for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.written, f)
    }
}

/// Declares the config struct of a kind: one struct for its whole table, so
/// serde refuses an unknown key and keeps its line and column. Each struct has
/// the keys that every source has (`description`, `refresh_interval_seconds`,
/// `expiry_interval_seconds`); the
/// family `gateway` adds the keys of a Gateway target and implements
/// [`GatewayKeys`], and the family `memory` adds `write` and `prefetch`, and
/// implements [`MemoryKeys`]. The kind's own fields follow.
///
/// ```ignore
/// stash_backend::source_config! {
///     /// The keys of an aws-context source.
///     pub struct AwsContextConfig: gateway {
///         /// The knowledge graph to search.
///         pub context_graph_id: NonBlank,
///     }
/// }
/// ```
#[macro_export]
macro_rules! source_config {
    ($(#[$meta:meta])* $vis:vis struct $name:ident { $($fields:tt)* }) => {
        $crate::__source_config_struct! { [$(#[$meta])*] $vis $name {} { $($fields)* } }
    };
    ($(#[$meta:meta])* $vis:vis struct $name:ident: gateway { $($fields:tt)* }) => {
        $crate::__source_config_struct! { [$(#[$meta])*] $vis $name {
            /// The Gateway's URL, for example
            /// `https://<id>.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp`.
            #[schemars(title = "Gateway URL")]
            pub gateway_url: ::std::string::String,
            /// The region that SigV4 signs for. With no region, it comes from the
            /// URL's host.
            #[serde(default, skip_serializing_if = "::std::option::Option::is_none")]
            #[schemars(title = "Gateway region")]
            pub region: ::std::option::Option<$crate::NonBlank>,
            /// How each request is authorized: `sigv4`, `bearer`, or `none` (the
            /// default, which sends no credential).
            #[serde(default, skip_serializing_if = "::stash_backend::is_default_auth")]
            #[schemars(
                title = "Gateway auth",
                extend("default" = { "none": {} }, "x-suggested" = "sigv4")
            )]
            pub auth: $crate::EndpointAuth,
            /// More headers for each request, by name, each from `env` or `file`,
            /// for example `{ "X-ID-Token" = { file = "/run/id-token" } }`.
            #[serde(default, skip_serializing_if = "::stash_backend::Headers::is_empty")]
            #[schemars(title = "Gateway headers", extend("x-advanced" = true))]
            pub headers: $crate::Headers,
            /// The connector target, for example `web-search-tool`.
            #[schemars(title = "Gateway target")]
            pub target: $crate::Target,
            /// The Model Context Protocol (MCP) version to send. With none, the
            /// client sends its default.
            #[serde(default, skip_serializing_if = "::std::option::Option::is_none")]
            #[schemars(title = "Protocol version", extend("x-advanced" = true))]
            pub protocol_version: ::std::option::Option<$crate::NonBlank>,
        } { $($fields)* } }

        impl $crate::GatewayKeys for $name {
            fn endpoint(&self) -> ::std::result::Result<$crate::Endpoint, ::std::string::String> {
                $crate::Endpoint::gateway(
                    &self.gateway_url,
                    self.region.as_deref(),
                    self.auth.clone(),
                )
                .map(|endpoint| endpoint.with_headers(self.headers.clone()))
            }

            fn target(&self) -> &$crate::Target {
                &self.target
            }

            fn protocol_version(&self) -> ::std::option::Option<&str> {
                self.protocol_version.as_deref()
            }
        }
    };
    ($(#[$meta:meta])* $vis:vis struct $name:ident: memory { $($fields:tt)* }) => {
        $crate::__source_config_struct! { [$(#[$meta])*] $vis $name {
            /// What Stash writes back to this source. With none, it writes
            /// nothing.
            #[serde(default, skip_serializing_if = "::stash_backend::MemoryWrite::is_empty")]
            #[schemars(title = "Write back")]
            pub write: $crate::MemoryWrite,
            /// What to load when the mount starts. With none, the kind loads its
            /// default. An empty list loads only what the kind always loads.
            #[serde(default, skip_serializing_if = "::std::option::Option::is_none")]
            #[schemars(title = "Prefetch rule", extend("x-advanced" = true))]
            pub prefetch: ::std::option::Option<::std::vec::Vec<$crate::Selector>>,
        } { $($fields)* } }

        impl $crate::MemoryKeys for $name {}
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __source_config_struct {
    ([$($meta:tt)*] $vis:vis $name:ident { $($family:tt)* } { $($fields:tt)* }) => {
        #[derive(
            Clone,
            Debug,
            PartialEq,
            ::serde::Serialize,
            ::serde::Deserialize,
            $crate::__schemars::JsonSchema,
        )]
        #[serde(deny_unknown_fields)]
        #[schemars(crate = "::stash_backend::__schemars")]
        $($meta)*
        $vis struct $name {
            /// What the source holds, for the agent. Its `_sources` file shows it.
            #[serde(default, skip_serializing_if = "::std::string::String::is_empty")]
            #[schemars(title = "Description")]
            pub description: ::std::string::String,
            /// Seconds after a fetch when a record of this source is fetched
            /// again. 0 never fetches it again. With none, the top-level
            /// `refresh_interval_seconds`.
            #[serde(default, skip_serializing_if = "::std::option::Option::is_none")]
            #[schemars(title = "Refresh interval (seconds)")]
            pub refresh_interval_seconds: ::std::option::Option<u64>,
            /// Seconds after its last write or read when a file of this
            /// source leaves the mount. 0 keeps each file. With none, the
            /// top-level `expiry_interval_seconds`.
            #[serde(default, skip_serializing_if = "::std::option::Option::is_none")]
            #[schemars(title = "Expiry interval (seconds)")]
            pub expiry_interval_seconds: ::std::option::Option<u64>,
            $($family)*
            $($fields)*
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_value_is_what_the_program_prints_and_a_failure_never_shows_its_output() {
        let value = |table: &str| toml::from_str::<EnvValue>(table).unwrap();
        let sh = |script: &str| {
            let script = script.replace('"', "\\\"");
            value(&format!("command = [\"sh\", \"-c\", \"{script}\"]"))
        };

        assert_eq!(sh("printf ' s3cret\\n'").resolve().await.unwrap(), "s3cret");
        let failed = sh("echo leaked; exit 3").resolve().await.unwrap_err();
        assert!(failed.contains("sh failed"), "{failed}");
        assert!(!failed.contains("leaked"), "{failed}");
        let silent = sh("true").resolve().await.unwrap_err();
        assert!(silent.contains("printed nothing"), "{silent}");
        for refused in ["command = []", "command = [\" \"]"] {
            assert!(toml::from_str::<EnvValue>(refused).is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn a_command_that_leaves_a_process_on_its_output_fails_at_its_timeout_and_the_process_ends()
     {
        let pid_file = std::env::temp_dir().join(format!("stash-secret-{}", fastrand::u64(..)));
        let command = SecretCommand::try_from(vec![
            "sh".to_string(),
            "-c".to_string(),
            format!("sleep 300 & echo $! > {}; echo s3cret", pid_file.display()),
        ])
        .unwrap();

        let failed = tokio::time::timeout(
            Duration::from_secs(10),
            command.read_within(Duration::from_secs(1)),
        )
        .await
        .expect("the read ends at its timeout")
        .unwrap_err();

        assert!(failed.contains("did not finish"), "{failed}");
        assert!(!failed.contains("s3cret"), "{failed}");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let _ = std::fs::remove_file(&pid_file);
        // `ps` prints nothing for a process that is gone. A zombie (`Z`) is
        // dead too: a PID 1 that does not reap orphans keeps it for ever.
        let alive = || {
            std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .is_ok_and(|ps| {
                    let state = String::from_utf8_lossy(&ps.stdout);
                    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
                })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the process that the command left ends with it");
    }

    #[test]
    fn a_header_takes_a_secret_by_its_lowercase_name_and_never_one_that_the_request_sets() {
        let headers = |table: &str| toml::from_str::<Headers>(table);

        let read =
            headers("X-ID-Token = { file = \"/run/id\" }\nX-Tenant = { env = \"T\" }").unwrap();
        let names: Vec<&str> = read.iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["x-id-token", "x-tenant"]);

        let refused = [
            ("X-Tenant = \"acme\"", "a value is a secret, never text"),
            ("Authorization = { env = \"T\" }", "`auth` owns it"),
            ("Mcp-Session-Id = { env = \"T\" }", "the MCP client owns it"),
            ("X-Amz-Date = { env = \"T\" }", "SigV4 signs it"),
            ("Host = { env = \"T\" }", "the client sets it"),
            ("\"bad name\" = { env = \"T\" }", "not a header name"),
            (
                "X-Tenant = { env = \"T\" }\nx-tenant = { env = \"U\" }",
                "a name ignores case",
            ),
        ];
        for (table, why) in refused {
            assert!(headers(table).is_err(), "{why}: {table}");
        }
    }

    #[test]
    fn a_canonical_gateway_host_names_its_region_and_a_custom_host_needs_one() {
        let canonical = Endpoint::new(
            "https://gw.gateway.bedrock-agentcore.eu-west-1.amazonaws.com/mcp",
            None,
            EndpointAuth::SigV4(AwsCredentials::default()),
        )
        .unwrap();
        assert_eq!(canonical.region(), Some("eu-west-1"));

        let custom = "https://gateway.example.com/mcp";
        let error = Endpoint::new(custom, None, EndpointAuth::SigV4(AwsCredentials::default()))
            .unwrap_err();
        assert!(error.contains("set `region`"), "{error}");
        let named = Endpoint::new(
            custom,
            Some("us-west-2"),
            EndpointAuth::SigV4(AwsCredentials::default()),
        );
        assert_eq!(named.unwrap().region(), Some("us-west-2"));
        let bearer = EndpointAuth::Bearer(Secret::Env(NonBlank("TOKEN".to_string())));
        for auth in [bearer, EndpointAuth::Anonymous {}] {
            let unsigned = Endpoint::new(custom, None, auth.clone());
            assert_eq!(
                unsigned.unwrap().region(),
                None,
                "{auth:?} signs nothing, so it needs no region"
            );
        }

        assert!(
            Endpoint::new(
                "not a url",
                None,
                EndpointAuth::SigV4(AwsCredentials::default())
            )
            .is_err()
        );
    }

    #[test]
    fn a_region_is_lowercase_letters_digits_and_hyphens_and_a_host_can_name_one() {
        assert!(Region::try_from("us-east-1".to_string()).is_ok());
        for refused in ["", "US-EAST-1", "us east 1", "us_east_1"] {
            assert!(
                Region::try_from(refused.to_string()).is_err(),
                "{refused:?}"
            );
        }
        let of = |host: &str| Region::of_host(host).map(String::from);
        assert_eq!(
            of("gw.gateway.bedrock-agentcore.eu-west-1.amazonaws.com").as_deref(),
            Some("eu-west-1")
        );
        assert_eq!(
            of("bedrock-agentcore.ap-south-1.amazonaws.com").as_deref(),
            Some("ap-south-1")
        );
        assert_eq!(of("127.0.0.1").as_deref(), Some("us-east-1"));
        for none in [
            "gateway.example.com",
            "vpce-0abc.bedrock-agentcore.us-east-1.vpce.amazonaws.com",
        ] {
            assert_eq!(of(none), None, "{none}");
        }
    }

    #[test]
    fn an_endpoint_is_the_same_whether_its_region_is_written_or_inferred() {
        // `SharedClients` keys its clients by the endpoint, so two sources on
        // one Gateway share a client however they spell it.
        let url = "https://gw.gateway.bedrock-agentcore.us-east-1.amazonaws.com/mcp";
        let inferred =
            Endpoint::new(url, None, EndpointAuth::SigV4(AwsCredentials::default())).unwrap();
        let written = Endpoint::new(
            url,
            Some("us-east-1"),
            EndpointAuth::SigV4(AwsCredentials::default()),
        );
        assert_eq!(written.unwrap(), inferred);
    }

    #[test]
    fn auth_is_sigv4_with_the_default_chain_or_a_profile_or_a_bearer_variable_or_file_or_none() {
        #[derive(Deserialize)]
        struct Holder {
            auth: EndpointAuth,
        }
        let read = |text: &str| toml::from_str::<Holder>(text).map(|holder| holder.auth);
        assert_eq!(
            read("auth = { sigv4 = {} }").unwrap(),
            EndpointAuth::SigV4(AwsCredentials::default())
        );
        assert_eq!(
            read("auth = { sigv4 = { profile = \"team\" } }").unwrap(),
            EndpointAuth::SigV4(AwsCredentials {
                profile: Some(NonBlank("team".to_string()))
            })
        );
        assert_eq!(
            read("auth = { bearer = { env = \"TOKEN\" } }").unwrap(),
            EndpointAuth::Bearer(Secret::Env(NonBlank("TOKEN".to_string())))
        );
        assert_eq!(
            read("auth = { bearer = { file = \"/run/token\" } }").unwrap(),
            EndpointAuth::Bearer(Secret::File(SecretFile("/run/token".to_string())))
        );
        assert_eq!(
            read("auth = { none = {} }").unwrap(),
            EndpointAuth::Anonymous {}
        );
        assert!(read("auth = { bearer = { env = \" \" } }").is_err());
        assert!(read("auth = { bearer = {} }").is_err());
        assert!(read("auth = { bearer = { env = \"T\", file = \"/run/token\" } }").is_err());
        assert!(read("auth = { bearer = { file = \"token\" } }").is_err());
        assert!(read("auth = { bearer = { file = \"/home/~me/token\" } }").is_err());
        assert!(read("auth = { sigv4 = { profle = \"team\" } }").is_err());
    }

    crate::source_config! {
        /// A kind with one key of its own.
        struct Plain {
            folder: NonBlank,
        }
    }

    crate::source_config! {
        struct Remote: gateway {}
    }

    crate::source_config! {
        struct Notes: memory {
            folder: NonBlank,
        }
    }

    #[test]
    fn a_kind_config_has_the_keys_of_every_source_and_refuses_an_unknown_one_at_its_line() {
        let plain: Plain = toml::from_str(
            "description = \"Team notes\"\nrefresh_interval_seconds = 60\n\
             expiry_interval_seconds = 90\nfolder = \"notes\"\n",
        )
        .unwrap();
        assert_eq!(plain.description, "Team notes");
        assert_eq!(plain.refresh_interval_seconds, Some(60));
        assert_eq!(plain.expiry_interval_seconds, Some(90));
        assert_eq!(&*plain.folder, "notes");

        let error = toml::from_str::<Plain>("folder = \"notes\"\nfoldr = \"x\"\n").unwrap_err();
        assert!(error.message().contains("unknown field `foldr`"), "{error}");
        assert!(error.to_string().contains("line 2"), "{error}");
    }

    #[test]
    fn a_gateway_config_checks_its_endpoint_and_names_its_target() {
        let remote: Remote = toml::from_str(
            "gateway_url = \"https://gw.gateway.bedrock-agentcore.eu-west-1.amazonaws.com/mcp\"\n\
             target = \"web-search-tool\"\n",
        )
        .unwrap();
        assert_eq!(remote.endpoint().unwrap().region(), Some("eu-west-1"));
        assert_eq!(&**remote.target(), "web-search-tool");
        assert_eq!(remote.protocol_version(), None);
        assert_eq!(
            remote.endpoint().unwrap().auth(),
            &EndpointAuth::Anonymous {},
            "a table with no auth sends no credential"
        );

        let custom: Remote = toml::from_str(
            "gateway_url = \"https://gw.example.com/mcp\"\ntarget = \"t\"\nauth = { sigv4 = {} }\n",
        )
        .unwrap();
        assert!(custom.endpoint().unwrap_err().contains("set `region`"));
    }

    #[test]
    fn a_gateway_url_with_no_path_is_refused_with_the_url_that_ends_in_mcp() {
        let host = "https://gw.gateway.bedrock-agentcore.eu-west-1.amazonaws.com";
        for url in [host.to_string(), format!("{host}/")] {
            let remote: Remote =
                toml::from_str(&format!("gateway_url = {url:?}\ntarget = \"t\"\n")).unwrap();
            let error = remote.endpoint().unwrap_err();
            assert!(error.contains(&format!("use \"{host}/mcp\"")), "{error}");
        }
        let query: Remote =
            toml::from_str(&format!("gateway_url = \"{host}?x=1\"\ntarget = \"t\"\n")).unwrap();
        let error = query.endpoint().unwrap_err();
        assert!(
            error.contains(&format!("use \"{host}/mcp?x=1\"")),
            "{error}"
        );
        for path in ["/mcp", "/MCP", "/proxy/mcp"] {
            let remote: Remote =
                toml::from_str(&format!("gateway_url = \"{host}{path}\"\ntarget = \"t\"\n"))
                    .unwrap();
            assert!(remote.endpoint().is_ok(), "{path}");
        }
    }

    #[test]
    fn a_memory_config_writes_its_trajectory_back_only_with_a_named_actor() {
        let read = |text: &str| toml::from_str::<Notes>(&format!("folder = \"n\"\n{text}"));
        assert_eq!(read("").unwrap().write.trajectory, None);
        let writer = read("write.trajectory.actor = \"alice\"").unwrap();
        let actor = writer.write.trajectory.map(|trajectory| trajectory.actor);
        assert_eq!(actor.as_deref(), Some("alice"));
        assert!(read("write.trajectory.actor = \" \"").is_err());
        assert!(
            read("write.trajectory = {}").is_err(),
            "a trajectory needs its actor"
        );
        assert_eq!(read("").unwrap().prefetch, None);
    }

    #[test]
    fn a_notes_namespace_starts_and_ends_with_a_slash_and_holds_only_the_namespace_characters() {
        let namespace = |text: &str| NoteNamespace::try_from(text.to_string());
        for valid in ["/notes/", "/notes/alice/", "/a:b/c-d_e/", "/N0/"] {
            assert_eq!(namespace(valid).unwrap().as_str(), valid);
        }
        for refused in [
            "/",
            "//",
            "notes/",
            "/notes",
            "/notes//alice/",
            "/a::b/",
            "/:a/",
            "/a:/",
            "/notes/*/",
            "/notes/*",
            "/notes/al ice/",
            "/nötes/",
            "/notes/$/",
            " /notes/ ",
            "/notes/${user}/",
        ] {
            let error = namespace(refused).unwrap_err();
            assert!(error.contains("/notes/alice/"), "{refused}: {error}");
        }
        // Each part is a folder name, of at most 255 bytes.
        let parts = format!("{}/", "a".repeat(254)).repeat(4);
        let longest = format!("/{parts}ab/");
        assert_eq!(longest.len(), MAX_NOTE_NAMESPACE_CHARS);
        assert!(namespace(&longest).is_ok());
        let over = namespace(&format!("/{parts}abc/"));
        assert!(over.unwrap_err().contains("at most 1024"));
        assert!(namespace(&format!("/{}/", "a".repeat(256))).is_err());
    }
}
