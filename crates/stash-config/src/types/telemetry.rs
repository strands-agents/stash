//! The `[telemetry]` table: the collector that a mount sends its metrics and
//! its traces to, besides its own metrics file.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use stash_backend::{NonBlank, Secret, SecretFile};

use crate::defaults;

/// The `[telemetry]` table. Without `export`, the metrics stay in
/// `mounts/<name>/metrics/metrics.jsonl`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TelemetryBlock {
    /// Send the metrics and the traces of the mount to one OpenTelemetry
    /// collector, at `{endpoint}/v1/metrics` and `{endpoint}/v1/traces`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export: Option<ExportBlock>,
}

/// A kind of telemetry that a collector receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    /// The snapshot of the counters, every 60 seconds.
    Metrics,
    /// The spans of each operation and each call to a source, in batches.
    Traces,
}

/// The `[telemetry.export]` table: an OTLP/HTTP collector. Stash posts
/// protobuf to `{endpoint}/v1/metrics` and `{endpoint}/v1/traces`, with one
/// try and no redirect. The variables `OTEL_*` have no effect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportBlock {
    /// The base URL of the collector: `https`, or `http` on the loopback. It
    /// holds no user, query, or fragment.
    pub endpoint: String,
    /// How long one post may take, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 120), extend("default" = defaults::TELEMETRY_TIMEOUT_SECONDS))]
    pub timeout_seconds: Option<u64>,
    /// How the post proves who sends it. The credential is read at each post,
    /// from `env` or `file`, and it is never printed.
    #[serde(default, skip_serializing_if = "ExportAuth::is_none")]
    pub auth: ExportAuth,
    /// The signals that go to the collector, each one time. Without it, both go.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("default" = ["metrics", "traces"], "uniqueItems" = true, "minItems" = 1))]
    pub signals: Option<Vec<Signal>>,
}

/// The credential of a post to the collector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExportAuth {
    /// No credential, for a collector that needs none.
    // A table, as the other variants are, so that the form asks for `auth` as
    // one choice of variants.
    #[serde(rename = "none")]
    Anonymous {},
    /// `Authorization: Bearer <token>`, with the token from `env` or `file`.
    Bearer(Secret),
    /// One header with a secret value, such as `x-api-key`.
    Header(HeaderSecret),
}

/// A header whose value comes from `env` or `file`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "HeaderKeys", into = "HeaderKeys")]
pub struct HeaderSecret {
    pub name: String,
    pub value: Secret,
}

/// The keys of a `header` table, as a config spells them: `name`, and one of
/// `env` and `file`.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("minProperties" = 2, "maxProperties" = 2))]
struct HeaderKeys {
    /// The name of the header.
    name: String,
    /// The environment variable that holds the value. The daemon reads its
    /// own environment, so a new value needs a daemon restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    env: Option<NonBlank>,
    /// The file that holds the value, read at each post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<SecretFile>,
}

impl TryFrom<HeaderKeys> for HeaderSecret {
    type Error = String;

    fn try_from(keys: HeaderKeys) -> Result<Self, String> {
        Ok(HeaderSecret {
            name: keys.name,
            value: Secret::one_of(keys.env, keys.file)?,
        })
    }
}

impl From<HeaderSecret> for HeaderKeys {
    fn from(header: HeaderSecret) -> Self {
        let (env, file) = match header.value {
            Secret::Env(env) => (Some(env), None),
            Secret::File(file) => (None, Some(file)),
        };
        HeaderKeys {
            name: header.name,
            env,
            file,
        }
    }
}

impl Default for ExportAuth {
    fn default() -> Self {
        ExportAuth::Anonymous {}
    }
}

impl ExportAuth {
    pub(crate) fn is_none(&self) -> bool {
        matches!(self, ExportAuth::Anonymous {})
    }
}

/// The collector of a mount, with every default applied.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryExport {
    pub endpoint: String,
    pub timeout_seconds: u64,
    pub auth: ExportAuth,
    pub metrics: bool,
    pub traces: bool,
}

#[cfg(test)]
mod tests;
