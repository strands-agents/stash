use std::path::Path;

use stash_tests::mount::{MEMORY, Mount, SOURCE, Source, md_files};
use stash_tests::search::{bodies, hit_paths, path as search_path};
use stash_tests::{fixture, init_logging, test_memory_arn};

const QUERY: &str = "which locker holds the spare lamp of the north pier lighthouse";

fn arn() -> Option<String> {
    init_logging();
    let arn = test_memory_arn();
    if arn.is_none() {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
    }
    arn
}

fn start(arn: &str) -> Mount {
    Mount::builder()
        .source(
            Source::new(SOURCE, arn)
                .hydrating(fixture::FACTS)
                .hydrating(fixture::PREFERENCES)
                .hydrating_at_most(fixture::SEARCH_TEST, 0),
        )
        .start()
}

fn await_hydration(mount: &mut Mount) {
    let dir = mount.namespace_dir(fixture::FACTS);
    let expected = fixture::RECORDS
        .iter()
        .filter(|(ns, _)| *ns == fixture::FACTS)
        .count();
    mount.await_ready(&dir, |dir| md_files(dir).len() >= expected);
}

fn search_json(mount: &Mount, path: &str) -> serde_json::Value {
    stash_tests::search::json(mount, path, QUERY)
}

#[test]
fn search_materializes_a_matching_record() {
    let Some(arn) = arn() else { return };

    let mut mount = start(&arn);
    await_hydration(&mut mount);

    let report = search_json(&mount, &search_path("actor/ci_reader/searchtest/*"));
    assert_eq!(report["query"], QUERY);
    // A seeded record has no strategy type, so its preview is its whole text.
    stash_tests::search::assert_previews_match_files(&report, str::to_string);

    let hits = hit_paths(&report);
    assert!(
        !hits.is_empty(),
        "search returned no hits\n{report:#}\n{}",
        mount.tree()
    );
    for path in &hits {
        assert!(
            Path::new(path).starts_with(mount.mount_point()),
            "hit {path} is not under the mount point {}",
            mount.mount_point().display()
        );
    }

    let found = bodies(&report);
    assert!(
        found
            .iter()
            .any(|body| body.contains(fixture::SPARE_LAMP_LOCKER)),
        "no hit read back with {:?}, got {found:?}\n{}",
        fixture::SPARE_LAMP_LOCKER,
        mount.tree()
    );
}

#[test]
fn search_stays_within_the_path_it_was_given() {
    let Some(arn) = arn() else { return };

    let mut mount = start(&arn);
    await_hydration(&mut mount);

    let facts = search_json(&mount, &search_path("actor/ci_reader/facts"));
    let scoped = hit_paths(&facts);
    assert!(
        !scoped.is_empty(),
        "an exact namespace scope returned nothing\n{facts:#}\n{}",
        mount.tree()
    );
    for path in &scoped {
        assert!(
            Path::new(path).starts_with(mount.namespace_dir(fixture::FACTS)),
            "a search scoped to {} returned {path}",
            fixture::FACTS
        );
    }

    let searchtest = mount.namespace_dir(fixture::SEARCH_TEST);
    for scope in ["actor/ci_reader/*", "*"] {
        let hits = hit_paths(&search_json(&mount, &search_path(scope)));
        assert!(
            hits.iter()
                .any(|path| Path::new(path).starts_with(&searchtest)),
            "a search scoped to {scope} did not reach {}, got {hits:?}",
            searchtest.display()
        );
    }
}

#[test]
fn search_fails_clearly_when_it_cannot_be_served() {
    let Some(arn) = arn() else { return };

    let mut mount = start(&arn);
    await_hydration(&mut mount);

    let absent = format!("/{MEMORY}/absent/actor");
    let unknown = mount.cli_bare(&["search", mount.name(), QUERY, "--path", &absent]);
    assert_eq!(
        unknown.code, 1,
        "a search against an unknown path should fail:\n{}",
        unknown.text
    );
    assert!(
        unknown
            .text
            .contains(&format!("Available: /{MEMORY}/{SOURCE}")),
        "the error should name the mounts that do exist:\n{}",
        unknown.text
    );

    mount.unmount();

    // The daemon outlives an `unmount` — it supervises other mounts — so this
    // still reaches a live daemon, which simply no longer has this mount.
    let unmounted = mount.cli_bare(&[
        "search",
        mount.name(),
        QUERY,
        "--path",
        &search_path("actor/ci_reader/*"),
    ]);
    assert_eq!(
        unmounted.code, 1,
        "a search against an unmounted path should fail:\n{}",
        unmounted.text
    );
    assert!(
        unmounted.text.contains("no mount named") && unmounted.text.contains("stash ls"),
        "the error should say the mount is gone and how to look:\n{}",
        unmounted.text
    );

    // With no daemon at all there is nothing to serve a search, so the error has
    // to point at mounting rather than at listing.
    let stopped = mount.cli_bare(&["daemon", "stop"]);
    assert_eq!(
        stopped.code, 0,
        "stopping the daemon failed:\n{}",
        stopped.text
    );
    let unserved = mount.cli_bare(&[
        "search",
        mount.name(),
        QUERY,
        "--path",
        &search_path("actor/ci_reader/*"),
    ]);
    assert_eq!(
        unserved.code, 1,
        "a search with no daemon should fail:\n{}",
        unserved.text
    );
    assert!(
        unserved.text.contains("is being served")
            && unserved.text.contains("already-mounted filesystem"),
        "the error should say the filesystem is not mounted in this environment:\n{}",
        unserved.text
    );
}
