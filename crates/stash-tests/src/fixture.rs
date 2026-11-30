pub const ACTOR: &str = "/actor/ci_reader/";
pub const FACTS: &str = "/actor/ci_reader/facts/";
pub const PREFERENCES: &str = "/actor/ci_reader/preferences/";
pub const SEARCH_TEST: &str = "/actor/ci_reader/searchtest/";
pub const CACHE_TEST: &str = "/actor/ci_reader/cachetest/";
/// A namespace of this run that `seed` leaves empty. A test that needs a record
/// which hydration cannot have loaded writes one here after its mount is warm
/// (`provision::seed_one`), because the standing profile searches of a memory
/// source run over every configured namespace: a record that is there at mount
/// time is on disk before the agent starts, whatever its text says. Take `run`
/// from `marker`, because a record that an earlier run wrote stays in the test
/// memory. The namespace is outside [`ACTOR`], so that a test which hydrates
/// that whole prefix does not grow one directory for each run.
pub fn late_test(run: &str) -> String {
    format!("/actor/latetest_{run}/")
}

/// Unguessable on purpose: an agent can only produce these by reading the mount.
pub const DASHBOARD_CODE_NAME: &str = "quorvel";
pub const SPARE_LAMP_LOCKER: &str = "tessik";

pub const RECORDS: &[(&str, &str)] = &[
    (
        FACTS,
        "Deployments to the staging fleet run every weekday at 14:00 UTC.",
    ),
    (
        FACTS,
        "The on-call rotation hands over on Wednesday mornings.",
    ),
    (FACTS, "The internal build dashboard is code-named quorvel."),
    (
        PREFERENCES,
        "Prefers timestamps in UTC and sizes in binary units.",
    ),
    (
        SEARCH_TEST,
        "The spare lamp of the north pier lighthouse is kept in locker tessik.",
    ),
    (
        CACHE_TEST,
        "The release checklist lives at the top of the deployment runbook.",
    ),
];

pub fn texts_in(namespace: &str) -> Vec<&'static str> {
    RECORDS
        .iter()
        .filter(|(ns, _)| *ns == namespace)
        .map(|(_, text)| *text)
        .collect()
}

/// The record that a test writes into [`late_test`] after its mount is warm.
/// `seed` does not write it.
pub const LATE_RECORD: &str = "The night watchman of the east breakwater is called vornish.";
/// The answer that [`LATE_RECORD`] holds, which an agent can give only by
/// searching for it.
pub const NIGHT_WATCHMAN: &str = "vornish";

/// The text of a memory file: the file before its metadata block.
pub fn body(text: &str) -> &str {
    text.rsplit_once("\n\n````yaml\n")
        .map_or(text, |(body, _)| body)
}
