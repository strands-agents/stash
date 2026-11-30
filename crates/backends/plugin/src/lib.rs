#![forbid(unsafe_code)]

//! A source that a plugin serves: a program that Stash starts, and talks
//! to over the plugin protocol, JSON-RPC 2.0 on the program's stdin and
//! stdout. `docs/user/plugins.md` gives the protocol.

mod client;

use std::collections::BTreeMap;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use stash_backend::{
    BackendDirPath, BackendError, BackendId, Capability, CapabilitySet, Cursor, EnvValue, FileName,
    FileProjection, Gets, HydrationPlan, Ingests, ListRequest, Lists, NonBlank, Page, Result, Role,
    Scored, SearchRequest, Searches, SharedClients, Source, Templates, Timestamp, WriteBack,
    WriteItem, chosen_path, dated_name,
};

use crate::client::{Client, Handshake};

/// The mount runs the steps of a plan one after another when it starts.
const MAX_STEPS: usize = 10;

const MAX_STEP_RECORDS: usize = 100;

stash_backend::source_config! {
    /// A source that a plugin serves: a program that Stash starts and talks
    /// to over the plugin protocol.
    pub struct PluginConfig {
        /// The plugin's name, for example `mem0`. Stash runs the program
        /// `stash-source-<plugin>` from the daemon's `PATH`.
        #[schemars(title = "Plugin")]
        pub plugin: NonBlank,
        /// The program and its arguments to run instead, for example
        /// `["python3", "mem0_plugin.py"]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(title = "Command", extend("x-advanced" = true))]
        pub command: Vec<String>,
        /// The plugin's own settings. Stash gives them to the plugin as
        /// they are.
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        #[schemars(title = "Settings")]
        pub settings: Map<String, Value>,
        /// The plugin's environment, as for a local MCP server: the plugin gets
        /// these variables and the ones that each local server gets, and no
        /// other variable of the daemon. A value is text, `{ from_env = "NAME" }`,
        /// `{ file = "/path" }`, or `{ command = ["program", "arg"] }`.
        /// Stash reads each one again each time that the plugin starts.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        #[schemars(title = "Environment")]
        pub env: BTreeMap<String, EnvValue>,
        /// What Stash writes back to the plugin. With none, it writes
        /// nothing.
        #[serde(default, skip_serializing_if = "PluginWrite::is_empty")]
        #[schemars(title = "Write back")]
        pub write: PluginWrite,
    }
}

/// What a plugin source writes back. Each table that is there turns its write
/// on: `write.trajectory = {}`.
#[derive(
    Clone, Debug, Default, PartialEq, Serialize, Deserialize, stash_backend::__schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "stash_backend::__schemars")]
pub struct PluginWrite {
    /// Write the trajectory of the agent, its turns and tool calls, back to
    /// the plugin. The plugin must ingest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(title = "Write trajectory")]
    pub trajectory: Option<PluginTrajectory>,
}

impl PluginWrite {
    pub fn is_empty(&self) -> bool {
        self.trajectory.is_none()
    }
}

/// The trajectory write of a plugin. It has no keys: the plugin's `settings`
/// name where each turn goes.
#[derive(
    Clone, Debug, PartialEq, Serialize, Deserialize, stash_backend::__schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
#[schemars(crate = "stash_backend::__schemars")]
pub struct PluginTrajectory {}

impl PluginConfig {
    /// The program to run, and its arguments.
    pub fn program(&self) -> (String, &[String]) {
        match self.command.split_first() {
            Some((program, args)) => (program.clone(), args),
            None => (format!("stash-source-{}", &*self.plugin), &[]),
        }
    }
}

/// A running plugin, and what it said that it can do when it started.
pub struct Plugin {
    client: Client,
    handshake: Handshake,
    plugin: String,
    /// The plugin's settings as JSON text. They name the store that the plugin
    /// writes to, so they are part of the token of each batch.
    settings_json: String,
    plan: HydrationPlan,
}

impl Plugin {
    async fn started(config: &PluginConfig, client: Client) -> Result<Self> {
        let handshake_response = client.handshake().await?;
        if config.write.trajectory.is_some() && !handshake_response.serves(Capability::Ingest) {
            return Err(BackendError::validation().with_code(format!(
                "the source sets `write.trajectory`, but {} does not ingest",
                client.name
            )));
        }
        Ok(Plugin {
            plan: plan(&client, &handshake_response).await?,
            handshake: handshake_response,
            plugin: config.plugin.to_string(),
            settings_json: Value::Object(config.settings.clone()).to_string(),
            client,
        })
    }

    #[cfg(test)]
    async fn with_start(config: &PluginConfig, start: stash_backend::stdio::Start) -> Result<Self> {
        Plugin::started(config, Client::with_start(config, start)).await
    }
}

impl Source for Plugin {
    type Config = PluginConfig;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new()
        .list()
        .get()
        .search()
        .ingest()
        .offered_by(|plugin, capability| plugin.handshake.serves(capability));

    fn validate_config(config: &PluginConfig) -> std::result::Result<(), String> {
        let name = &*config.plugin;
        if !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(format!(
                "plugin {name:?} must have only a-z, 0-9, '-', and '_', because it names the program stash-source-{name}"
            ));
        }

        if config
            .command
            .first()
            .is_some_and(|program| program.trim().is_empty())
        {
            return Err("the first part of `command` is the program, and it is empty".into());
        }

        if let Some(variable) = config
            .env
            .keys()
            .find(|variable| variable.is_empty() || variable.contains(['=', '\0']))
        {
            return Err(format!("{variable:?} cannot be the name of a variable"));
        }
        Ok(())
    }

    async fn init(config: PluginConfig, _clients: &SharedClients) -> Result<Self> {
        let client = Client::new(&config);
        Plugin::started(&config, client).await
    }

    fn source_description(&self) -> Option<String> {
        let served = format!("Served by the plugin `{}`.\n", self.plugin);
        Some(match &self.handshake.description {
            Some(description) => format!("{served}\n{}\n", description.trim_end()),
            None => served,
        })
    }

    fn hydration_plan(&self) -> HydrationPlan {
        self.plan.clone()
    }

    async fn stop(&self) {
        self.client.stop().await;
    }
}

/// What the mount loads when it starts: the plugin's answer to `plan`, or
/// nothing for a plugin that does not plan.
async fn plan(client: &Client, handshake: &Handshake) -> Result<HydrationPlan> {
    if !handshake.plans {
        return Ok(HydrationPlan::default());
    }

    let plan: HydrationPlan = client.call("plan", json!({})).await?;
    let name = &client.name;
    let refuse = |reason: String| Err(BackendError::validation().with_code(reason));
    if plan.steps.len() > MAX_STEPS {
        return refuse(format!(
            "the plan of {name} has {} steps, and a plan has at most {MAX_STEPS}",
            plan.steps.len()
        ));
    }
    if !plan.listings().is_empty() && !handshake.serves(Capability::List) {
        return refuse(format!(
            "the plan of {name} lists, but {name} does not serve `list`"
        ));
    }
    if !plan.searches().is_empty() && !handshake.serves(Capability::Search) {
        return refuse(format!(
            "the plan of {name} searches, but {name} does not serve `search`"
        ));
    }
    if plan.listings().iter().any(|list| {
        list.limit
            .is_none_or(|limit| limit.get() > MAX_STEP_RECORDS)
    }) || plan
        .searches()
        .iter()
        .any(|search| search.limit.get() > MAX_STEP_RECORDS)
    {
        return refuse(format!(
            "each step of the plan of {name} needs a `limit` of at most {MAX_STEP_RECORDS}"
        ));
    }
    if !plan.invokes().is_empty() {
        return refuse(format!(
            "the plan of {name} calls a tool, and a plugin has no tools"
        ));
    }
    if plan
        .searches()
        .iter()
        .any(|search| search.query.trim().is_empty())
    {
        return refuse(format!("the plan of {name} has a search with no query"));
    }
    Ok(plan)
}

/// A record as a plugin sends it, and its file. The plugin chooses the folder,
/// the name, and the bytes of the file, because only it knows its data. Stash
/// keeps only the checks that a plugin cannot do for itself: [`chosen_path`],
/// and the `Index` holds names that differ only by case as one name.
#[derive(Serialize, Deserialize)]
struct Record {
    id: NonBlank,
    /// `body` in the protocol. A template reads it as `text`, because the
    /// preview template reads `body` as the whole file.
    #[serde(rename(deserialize = "body"))]
    text: String,
    #[serde(default, deserialize_with = "chosen_dir")]
    dir: BackendDirPath,
    /// The whole file name. With none, a dated name from the text.
    #[serde(default, deserialize_with = "chosen_name")]
    name: Option<String>,
    #[serde(default)]
    preview: Option<String>,
    #[serde(default)]
    created_at: Option<Timestamp>,
    #[serde(default)]
    updated_at: Option<Timestamp>,
}

fn chosen_dir<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BackendDirPath, D::Error> {
    let dir = String::deserialize(deserializer)?;
    chosen_path(&dir)
        .and_then(|dir| BackendDirPath::parse(&dir).map_err(|error| error.to_string()))
        .map_err(|error| de::Error::custom(format!("the folder {dir:?}: {error}")))
}

fn chosen_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let Some(name) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let checked = chosen_path(&name).and_then(|name| {
        FileName::new(name.as_str()).map_err(|error| error.to_string())?;
        Ok(name)
    });
    checked
        .map(Some)
        .map_err(|error| de::Error::custom(format!("the name {name:?}: {error}")))
}

/// A Markdown file is the text, then the time of the fetch in a fenced YAML
/// block. Any other file is the text alone, so that a JSON or CSV file stays
/// valid. The preview is the one that the plugin gives, or the text.
static MARKDOWN: Templates = Templates::new(
    include_str!("../templates/body.md.j2"),
    include_str!("../templates/preview.j2"),
);
static EXACT: Templates = Templates::new("{{ text }}", include_str!("../templates/preview.j2"));

impl FileProjection for Record {
    fn templates(&self) -> &'static Templates {
        let markdown = self.name.as_deref().is_none_or(|name| {
            name.rsplit_once('.')
                .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("md"))
        });
        if markdown { &MARKDOWN } else { &EXACT }
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn file_name(&self) -> Result<FileName> {
        match &self.name {
            Some(name) => FileName::new(name.as_str())
                .map_err(|error| BackendError::malformed(format!("the name {name:?}: {error}"))),
            None => dated_name(self.created_at, &self.text),
        }
    }

    fn dir(&self) -> &BackendDirPath {
        &self.dir
    }

    fn created_at(&self) -> Option<Timestamp> {
        self.created_at
    }

    fn updated_at(&self) -> Option<Timestamp> {
        self.updated_at
    }
}

#[derive(Deserialize)]
struct Listed {
    records: Vec<Record>,
    #[serde(default)]
    next: Option<String>,
}

impl Lists for Plugin {
    async fn list(&self, request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
        let listed: Listed = self.client.call("list", request).await?;
        Ok(Page {
            items: listed.records,
            next: listed.next.map(Cursor::new),
        }
        .boxed())
    }
}

#[derive(Serialize)]
struct GetParams<'a> {
    id: &'a str,
}

#[derive(Deserialize)]
struct Got {
    record: Record,
}

impl Gets for Plugin {
    async fn get(&self, id: &BackendId) -> Result<Box<dyn FileProjection>> {
        let got: Got = self.client.call("get", GetParams { id }).await?;
        Ok(Box::new(got.record))
    }
}

#[derive(Deserialize)]
struct Found {
    results: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    record: Record,
    #[serde(default)]
    score: Option<f64>,
}

impl Searches for Plugin {
    async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<Scored<Box<dyn FileProjection>>>> {
        let found: Found = self.client.call("search", request).await?;
        Ok(found
            .results
            .into_iter()
            .map(|hit| {
                Scored {
                    item: hit.record,
                    score: hit.score,
                }
                .boxed()
            })
            .collect())
    }
}

#[derive(Serialize)]
struct IngestParams<'a> {
    token: String,
    session: &'a str,
    turns: Vec<TurnParams<'a>>,
}

#[derive(Serialize)]
struct TurnParams<'a> {
    id: &'a str,
    role: &'static str,
    text: &'a str,
    at: Timestamp,
}

#[derive(Deserialize)]
struct Ingested {
    id: String,
}

impl Ingests for Plugin {
    /// The plugin's name, the program that serves it and its environment,
    /// and its settings: they choose the store that the plugin writes to.
    fn destination(config: &PluginConfig, what: WriteBack) -> Option<Vec<String>> {
        (what == WriteBack::Trajectory && config.write.trajectory.is_some()).then(|| {
            let (program, args) = config.program();
            let command: Vec<String> = std::iter::once(program)
                .chain(args.iter().cloned())
                .collect();
            vec![
                config.plugin.to_string(),
                Value::from(command).to_string(),
                serde_json::to_value(&config.env)
                    .unwrap_or_default()
                    .to_string(),
                Value::Object(config.settings.clone()).to_string(),
            ]
        })
    }

    async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
        let WriteItem::Trajectory(batch) = item else {
            return Err(BackendError::unsupported().with_code("a plugin takes no notes"));
        };
        let turns = batch
            .turns
            .iter()
            .map(|turn| TurnParams {
                id: &turn.id,
                role: match turn.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::Other => "other",
                },
                text: &turn.text,
                at: Timestamp(turn.at),
            })
            .collect();
        let params = IngestParams {
            token: batch.token_for(&[&self.plugin, &self.settings_json]),
            session: batch.session.as_str(),
            turns,
        };
        let ingested: Ingested = self.client.call("ingest", params).await?;
        Ok(ingested.id.into())
    }
}

#[cfg(test)]
mod tests;
