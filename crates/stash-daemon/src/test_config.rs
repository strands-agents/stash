//! Mount configs for the unit tests of this crate, written as the config file
//! writes them and read with the daemon's list of kinds.

use stash_config::{CliOverrides, load_config_str};

use stash_config::MountConfig;

/// The memory ARN that most tests use.
pub(crate) const MEMORY_ARN: &str =
    "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij";

/// A config at `/tmp/x` with the top-level keys `context` and then the source
/// tables `sources`.
pub(crate) fn config(context: &str, sources: &[String]) -> MountConfig {
    let document = format!(
        "version = 1\nmount_point = \"/tmp/x\"\n{context}\n\n{}",
        sources.join("\n")
    );
    load_config_str(&document, &CliOverrides::default())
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
    format!("[sources.{name}]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\n{auth}{keys}\n")
}
