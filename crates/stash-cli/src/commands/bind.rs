//! Give values to the template variables of a mount's config.
//!
//! A mount whose config holds `${...}` variables waits in
//! `pending_config_resolution`. When the last variable has a value, the daemon
//! starts the mount, and this command returns. `stash status` shows when it serves.

use std::collections::BTreeMap;

use stash_daemon::{ControlClient, home::StashHome};

use crate::output::outln;
use crate::{BindArgs, bootstrap};

pub fn run(args: BindArgs, home: &StashHome) -> i32 {
    super::exit_code("bind: ", run_inner(args, home))
}

fn run_inner(args: BindArgs, home: &StashHome) -> Result<(), String> {
    let values = values(args.set)?;
    let client = ControlClient::new(home.control_socket());
    // A daemon that this command starts would serve no mount to bind.
    bootstrap::require_daemon(&client, home)?;
    let unbound = client
        .bind(args.name.clone(), values)
        .map_err(|error| error.to_string())?;
    if unbound.is_empty() {
        outln!(
            "{:?} starts; run `stash status {}` to see when it is ready",
            args.name,
            args.name
        );
    } else {
        outln!("name: {}", args.name);
        outln!("state: pending_config_resolution");
        outln!("unbound: {}", unbound.join(", "));
    }
    Ok(())
}

/// The bindings of one command, by variable. A variable given twice must have
/// one value.
fn values(set: Vec<(String, String)>) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    for (key, value) in set {
        if let Some(other) = values.get(&key)
            && *other != value
        {
            return Err(format!(
                "--set gives {key} two values: {other:?} and {value:?}"
            ));
        }
        values.insert(key, value);
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::values;

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_string(), value.to_string())
    }

    #[test]
    fn a_variable_given_twice_with_one_value_binds_once_and_with_two_values_is_refused() {
        let same = values(vec![pair("actorId", "alice"), pair("actorId", "alice")]).unwrap();
        assert_eq!(same.len(), 1);

        let refused = values(vec![pair("actorId", "alice"), pair("actorId", "bob")]).unwrap_err();
        assert!(refused.contains("two values"), "{refused}");
    }
}
