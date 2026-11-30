//! The plugin protocol, on the side of Stash: the plugin's process, its
//! environment, the handshake, and one call of each method.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use stash_backend::stdio::{self, Start, StdioClient};
use stash_backend::{BackendError, BackendErrorKind, Capability, Result};
use tokio::sync::Mutex;

use crate::PluginConfig;

pub(crate) const PROTOCOL_VERSION: u64 = 1;

const INITIALIZE: &str = "initialize";

const TIMEOUT: Duration = Duration::from_secs(30);

const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct Handshake {
    pub(crate) capabilities: HashSet<Capability>,
    pub(crate) description: Option<String>,
    /// The plugin answers `plan`.
    pub(crate) plans: bool,
}

impl Handshake {
    pub(crate) fn serves(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

pub(crate) struct Client {
    pub(crate) name: String,
    settings: Map<String, Value>,
    start: Start,
    running: Mutex<Option<Arc<StdioClient>>>,
    /// What the first process serves. `Mounted` reads it only at start, so
    /// each later process must serve the same.
    served: OnceLock<HashSet<Capability>>,
}

impl Client {
    pub(crate) fn new(config: &PluginConfig) -> Self {
        let (program, args) = config.program();
        let start = stdio::start(&config.plugin, &program, args, &config.env);
        Client::with_start(config, start)
    }

    pub(crate) fn with_start(config: &PluginConfig, start: Start) -> Self {
        Client {
            name: config.plugin.to_string(),
            settings: config.settings.clone(),
            start,
            running: Mutex::new(None),
            served: OnceLock::new(),
        }
    }

    pub(crate) async fn handshake(&self) -> Result<Handshake> {
        let mut running = self.running.lock().await;
        let (connection, response) = self.connect().await?;
        *running = Some(Arc::new(connection));
        let _ = self.served.set(response.capabilities.clone());
        Ok(response)
    }

    /// Calls `method` with `params`, and reads its result as `T`.
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<T> {
        let params = serde_json::to_value(params)
            .map_err(|error| BackendError::malformed(format!("{method}: {error}")))?;
        let connection = self.connection().await?;
        let request = connection.request(method, Some(params), MAX_ANSWER_BYTES, TIMEOUT);
        let answered = stash_backend::api(method, request).await;
        let failed = match answered {
            Ok(result) => match decode(method, result) {
                Ok(value) => return Ok(value),
                Err(error) => error,
            },
            Err(error) => error.into_backend_error(method),
        };
        // A plugin that hangs may never answer.
        if failed.kind == BackendErrorKind::Timeout {
            let mut running = self.running.lock().await;
            if running
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(held, &connection))
            {
                *running = None;
            }
        }
        Err(failed)
    }

    /// The running plugin, or a new one when it is not running.
    async fn connection(&self) -> Result<Arc<StdioClient>> {
        let mut running = self.running.lock().await;
        if let Some(connection) = running.as_ref()
            && !connection.is_closed()
        {
            return Ok(Arc::clone(connection));
        }
        let (connection, handshake) = self.connect().await?;
        if self
            .served
            .get()
            .is_some_and(|served| *served != handshake.capabilities)
        {
            return Err(BackendError::validation().with_code(format!(
                "{} serves other methods than when the mount started; restart the mount",
                self.name
            )));
        }
        let connection = Arc::new(connection);
        *running = Some(Arc::clone(&connection));
        Ok(connection)
    }

    /// Stops the running process, and waits for it to end. A later call
    /// starts a new one.
    pub(crate) async fn stop(&self) {
        let running = self.running.lock().await.take();
        if let Some(connection) = running {
            connection.stop().await;
        }
    }

    /// Starts a new process, and shakes hands with it.
    async fn connect(&self) -> Result<(StdioClient, Handshake)> {
        let connection = (self.start)().await?;
        let params = json!({ "protocol_version": PROTOCOL_VERSION, "settings": self.settings });

        let handshake = connection.request(INITIALIZE, Some(params), MAX_ANSWER_BYTES, TIMEOUT);
        let handshake_response = stash_backend::api(INITIALIZE, handshake)
            .await
            .map_err(|error| error.into_backend_error(INITIALIZE))?;
        let version = handshake_response
            .get("protocol_version")
            .and_then(Value::as_u64);
        if version != Some(PROTOCOL_VERSION) {
            return Err(BackendError::validation().with_code(format!(
                "{} speaks the plugin protocol {}, and Stash speaks {PROTOCOL_VERSION}",
                self.name,
                version.map_or_else(|| "with no version".to_string(), |v| v.to_string()),
            )));
        }

        let names: Vec<&str> = handshake_response
            .get("capabilities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let capabilities = names
            .iter()
            .filter_map(|name| match *name {
                "list" => Some(Capability::List),
                "get" => Some(Capability::Get),
                "search" => Some(Capability::Search),
                "ingest" => Some(Capability::Ingest),
                // A capability that this version does not know is not used.
                _ => None,
            })
            .collect();

        let description = handshake_response
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);

        let plans = names.contains(&"plan");

        Ok((
            connection,
            Handshake {
                capabilities,
                description,
                plans,
            },
        ))
    }
}

/// The `result` of a response as `T`.
fn decode<T: DeserializeOwned>(method: &str, result: Value) -> Result<T> {
    serde_json::from_value(result).map_err(|error| {
        BackendError::malformed(format!("{method} returned a malformed result: {error}"))
    })
}
