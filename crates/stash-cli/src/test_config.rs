//! Mount configs for the unit tests of this crate, written as the config file
//! writes them.

use stash_config::MountConfig;
use stash_config::{CliOverrides, load_config_str};

/// A memory ARN for tests.
pub(crate) const MEMORY_ARN: &str =
    "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-abcdefghij";

/// The config of `document`, which must be valid.
pub(crate) fn config(document: &str) -> MountConfig {
    load_config_str(document, &CliOverrides::default())
        .unwrap_or_else(|error| panic!("valid config: {error}\n{document}"))
}

/// A memory source named `name` on [`MEMORY_ARN`], with the keys `keys`. It
/// signs with SigV4 unless `keys` set `auth`.
pub(crate) fn memory(name: &str, keys: &str) -> String {
    let auth = if keys.contains("auth") {
        ""
    } else {
        "auth = { sigv4 = {} }\n"
    };
    format!("\n[sources.{name}]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\n{auth}{keys}\n")
}
