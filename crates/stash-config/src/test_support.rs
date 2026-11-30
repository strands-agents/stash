//! What the config tests share: a minimal config of one memory source, and
//! reading the messages out of a validation error.

use crate::error::ConfigError;

/// The ARN of the memory that the tests' sources read.
pub(crate) const MEMORY_ARN: &str =
    "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij";

/// The `auth` line of the memory of [`minimal_config`], which a test that
/// sets its own `auth` takes out.
pub(crate) const SIGNED: &str = "auth = { sigv4 = {} }\n";

/// A config with a mount point and one `agentcore-memory` source named `team`,
/// and `extra` after the mount point. `extra` comes before the source, so it
/// may hold top-level keys and then tables of its own.
pub(crate) fn minimal_config(extra: &str) -> String {
    format!(
        r#"version = 1
mount_point = "/tmp/stash"
{extra}

[sources.team]
kind = "agentcore-memory"
arn = "{MEMORY_ARN}"
{SIGNED}"#
    )
}

pub(crate) fn validation_messages(error: ConfigError) -> Vec<String> {
    match error {
        ConfigError::Validation(messages) => messages,
        other => panic!("expected validation error, got {other}"),
    }
}

pub(crate) fn validation_message(error: ConfigError) -> String {
    validation_messages(error).join("\n")
}
