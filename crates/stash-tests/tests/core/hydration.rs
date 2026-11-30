use std::fs;

use stash_tests::mount::{Mount, SOURCE, Source, md_files};
use stash_tests::{fixture, init_logging, test_memory_arn};

const SECOND_SOURCE: &str = "team";
const BROKEN_SOURCE: &str = "broken";

const FACTS_CAP: usize = 2;

fn arn() -> Option<String> {
    init_logging();
    let arn = test_memory_arn();
    if arn.is_none() {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
    }
    arn
}

fn texts_in(namespace: &str) -> Vec<&'static str> {
    fixture::RECORDS
        .iter()
        .filter(|(ns, _)| *ns == namespace)
        .map(|(_, text)| *text)
        .collect()
}

fn bodies_in(dir: &std::path::Path) -> Vec<String> {
    md_files(dir)
        .iter()
        .map(|path| fs::read_to_string(path).unwrap_or_default())
        .collect()
}

fn await_files(mount: &mut Mount, source: &str, namespace: &str, expected: usize) {
    let dir = mount.namespace_dir_in(source, namespace);
    mount.await_ready(&dir, |dir| md_files(dir).len() >= expected);
}

#[test]
fn prefetch_selectors_are_accepted_and_hydrate() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::builder()
        .source(
            Source::new(SOURCE, &arn)
                .hydrating_at_most(fixture::FACTS, FACTS_CAP)
                .hydrating(fixture::PREFERENCES)
                .hydrating_at_most(fixture::SEARCH_TEST, 0),
        )
        .start();
    await_files(&mut mount, SOURCE, fixture::FACTS, FACTS_CAP);
    await_files(&mut mount, SOURCE, fixture::PREFERENCES, 1);

    let facts = md_files(&mount.namespace_dir(fixture::FACTS));
    assert!(
        texts_in(fixture::FACTS).len() > FACTS_CAP,
        "the fixture must hold more facts than the cap for this to test anything"
    );
    assert!(
        facts.len() >= FACTS_CAP,
        "the listing selector should hydrate at least its {FACTS_CAP} requested records; \
         standing profile searches may add more, got {facts:#?}"
    );

    let preferences = md_files(&mount.namespace_dir(fixture::PREFERENCES));
    assert_eq!(
        preferences.len(),
        texts_in(fixture::PREFERENCES).len(),
        "an uncapped namespace should hydrate every record, got {preferences:#?}"
    );
}

#[test]
fn two_sources_hydrate_into_their_own_directories() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::builder()
        .source(Source::new(SOURCE, &arn).hydrating(fixture::FACTS))
        .source(Source::new(SECOND_SOURCE, &arn).hydrating(fixture::PREFERENCES))
        .start();
    await_files(
        &mut mount,
        SOURCE,
        fixture::FACTS,
        texts_in(fixture::FACTS).len(),
    );
    await_files(
        &mut mount,
        SECOND_SOURCE,
        fixture::PREFERENCES,
        texts_in(fixture::PREFERENCES).len(),
    );

    for (source, namespace) in [
        (SOURCE, fixture::FACTS),
        (SECOND_SOURCE, fixture::PREFERENCES),
    ] {
        let dir = mount.namespace_dir_in(source, namespace);
        let mut got: Vec<String> = bodies_in(&dir);
        got.sort();

        assert_eq!(
            got.len(),
            texts_in(namespace).len(),
            "{} should hold only its own namespace's records\n{}",
            dir.display(),
            mount.tree()
        );
        for text in texts_in(namespace) {
            assert!(
                got.iter().any(|body| body.contains(text)),
                "{} is missing {text:?}\n{}",
                dir.display(),
                mount.tree()
            );
        }
    }

    let facts_tree = mount.namespace_dir_in(SOURCE, fixture::PREFERENCES);
    let preferences_tree = mount.namespace_dir_in(SECOND_SOURCE, fixture::FACTS);
    for stray in [facts_tree, preferences_tree] {
        assert!(
            md_files(&stray).is_empty(),
            "a namespace a source does not expose leaked into it: {}\n{}",
            stray.display(),
            mount.tree()
        );
    }
}

#[test]
fn a_broken_source_does_not_stop_the_others_hydrating() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::builder()
        .source(Source::new(SOURCE, &arn).hydrating(fixture::ACTOR))
        .source(Source::broken(BROKEN_SOURCE, &arn).hydrating(fixture::ACTOR))
        .start();
    await_files(
        &mut mount,
        SOURCE,
        fixture::FACTS,
        texts_in(fixture::FACTS).len(),
    );

    // The daemon logs `serving` only after each source finished hydrating.
    let log = mount.log();
    let broken_listed = log
        .lines()
        .position(|line| line.contains(BROKEN_SOURCE) && line.contains("hydration listing"));
    let served = log.lines().position(|line| line.contains("serving "));
    assert!(
        matches!((broken_listed, served), (Some(listed), Some(served)) if listed < served),
        "both sources should finish hydrating before the mount serves, so the \
         counts below are complete rather than partial\n--- mount log ---\n{log}"
    );

    for namespace in [fixture::FACTS, fixture::PREFERENCES] {
        let dir = mount.namespace_dir(namespace);
        assert_eq!(
            md_files(&dir).len(),
            texts_in(namespace).len(),
            "the healthy source should hydrate completely\n{}",
            mount.tree()
        );
    }

    let broken = mount.source_dir_in(BROKEN_SOURCE);
    assert!(
        mount.files().iter().all(|path| !path.starts_with(&broken)),
        "the broken source should contribute no files\n{}",
        mount.tree()
    );
    assert!(
        mount
            .log()
            .lines()
            .any(|line| line.contains(BROKEN_SOURCE) && line.contains("hydration listing")),
        "the mount log should record the broken source's failed listing\n--- mount log ---\n{}",
        mount.log()
    );
}

#[test]
fn every_source_failing_still_serves_a_live_empty_mount() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::builder()
        .source(Source::broken(BROKEN_SOURCE, &arn).hydrating(fixture::ACTOR))
        .start();
    let broken = mount.source_dir_in(BROKEN_SOURCE);
    mount.await_ready(&broken, |path| path.is_dir());

    assert!(
        md_files(&broken).is_empty(),
        "a failed listing should leave the source empty, got\n{}",
        mount.tree()
    );

    let status = mount.status();
    assert!(
        status.text.contains("state: ready"),
        "the mount should still be live:\n{}",
        status.text
    );
}

/// A record whose refresh interval ends is got again from the memory by its
/// id: its `stash-fetched-at` moves on, and the rest of its file stays, so the
/// get reads a record as the list of the hydration does.
#[test]
fn a_record_got_again_at_its_refresh_keeps_the_text_of_its_file() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::builder()
        .source(
            Source::new(SOURCE, &arn)
                .hydrating(fixture::PREFERENCES)
                .refresh_interval(1),
        )
        .start();
    await_files(&mut mount, SOURCE, fixture::PREFERENCES, 1);
    let dir = mount.namespace_dir(fixture::PREFERENCES);
    let before = bodies_in(&dir);

    // The refresher gets each record again once a second.
    std::thread::sleep(std::time::Duration::from_secs(4));
    let after = bodies_in(&dir);

    let without_fetch = |bodies: &[String]| -> Vec<String> {
        bodies
            .iter()
            .map(|body| {
                body.lines()
                    .filter(|line| !line.starts_with("stash-fetched-at:"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    };
    assert_ne!(after, before, "no record was got again\n{}", mount.log());
    assert_eq!(
        without_fetch(&after),
        without_fetch(&before),
        "a refresh changed a file that the memory did not\n{}",
        mount.log()
    );
}

/// A record of the user-preference strategy, whose text is JSON, and one of
/// the summary strategy, whose text is `<topic>` blocks, each show as a file
/// with a heading for each part, and a search previews them the same way.
/// The memory is a `MockGateway`, which names the strategy in the metadata of
/// each record as the service does.
#[test]
fn a_preference_and_a_summary_show_with_a_heading_for_each_part() {
    use stash_tests::mock_gateway::{MockGateway, Record};
    init_logging();
    const NAMESPACE: &str = "/actor/ci/";
    let record = |id: &str, text: &str| Record {
        id: id.to_string(),
        namespace: NAMESPACE.to_string(),
        text: text.to_string(),
        listed: true,
        answers: Vec::new(),
    };
    let gateway = MockGateway::start();
    gateway.remember(vec![
        record(
            "mem-preference",
            r#"{"context": "The user asked for the build log.", "preference": "Wants logs in plain text.", "categories": ["format", "logs"]}"#,
        ),
        record(
            "mem-summary",
            "<topic name=\"Deploys &amp; rollbacks\">\n    A deploy runs at noon. It rolls back on a failed check.\n</topic>",
        ),
    ]);
    gateway.strategy("mem-preference", "USER_PREFERENCE");
    gateway.strategy("mem-summary", "SUMMARIZATION");
    let mut mount = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(NAMESPACE))
        .start();
    let dir = mount.namespace_dir(NAMESPACE);
    mount.await_ready(&dir, |dir| md_files(dir).len() == 2);

    let bodies = bodies_in(&dir).join("\n---\n");
    for part in [
        "## Context\n\nThe user asked for the build log.",
        "## Preference\n\nWants logs in plain text.",
        "## Categories\n\n- format\n- logs",
        "## Deploys & rollbacks\n\nA deploy runs at noon. It rolls back on a failed check.",
    ] {
        assert!(bodies.contains(part), "no {part:?} in\n{bodies}");
    }

    let report = stash_tests::search::json(
        &mount,
        &stash_tests::search::path("actor/ci/*"),
        "logs deploy",
    );
    let previews: Vec<String> = report["results"][0]["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hit| hit["preview"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        previews
            .iter()
            .any(|preview| preview.contains("Wants logs in plain text.")),
        "{previews:?}"
    );
    assert!(
        previews
            .iter()
            .any(|preview| preview.starts_with("Deploys & rollbacks: A deploy runs at noon.")),
        "{previews:?}"
    );
}
