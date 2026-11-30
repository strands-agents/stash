//! The `harnesses` key: its schema, and the rule that names each harness one
//! time. A harness has no paths: where it keeps its hook configuration and its
//! steering file is the harness's convention, and `attach DIR` and
//! `attach --global` say which of the two places to write.

use schemars::{Schema, SchemaGenerator};
use stash_sync::Harness;

/// The JSON schema of `harnesses`: the name of each harness, each one time.
pub(crate) fn harnesses_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "type": "array",
        "items": { "enum": Harness::ALL },
        "uniqueItems": true,
    })
}

/// The first harness that `harnesses` names a second time, as a problem. Two
/// entries for one harness would install the same hook twice, with no defined
/// order between them.
pub(crate) fn repeated(harnesses: &[Harness]) -> Option<String> {
    harnesses.iter().enumerate().find_map(|(i, harness)| {
        let first = harnesses
            .iter()
            .take(i)
            .position(|earlier| earlier == harness)?;
        Some(format!(
            "harnesses[{i}] repeats {:?} (first at harnesses[{first}]); list each harness once",
            harness.as_str()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_named_two_times_is_a_problem_at_its_second_index() {
        assert_eq!(repeated(&[Harness::Claude, Harness::Kiro]), None);
        assert_eq!(
            repeated(&[Harness::Claude, Harness::Kiro, Harness::Claude]).as_deref(),
            Some("harnesses[2] repeats \"claude\" (first at harnesses[0]); list each harness once")
        );
    }
}
