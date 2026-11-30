use std::fs;

use stash_tests::mount::{Mount, SOURCE, md_files};
use stash_tests::{fixture, test_memory_arn};

const NAMESPACES: [&str; 2] = [fixture::FACTS, fixture::PREFERENCES];

fn mount_exposes_the_configured_source(mount: &mut Mount) {
    let source = mount.source_dir();
    mount.await_ready(&source, |p| p.is_dir());

    assert!(
        source.is_dir(),
        "expected the mount to expose {SOURCE}/, saw:\n{}",
        mount.tree()
    );
}

fn hydration_lists_one_file_per_seeded_record(mount: &mut Mount) {
    for namespace in NAMESPACES {
        let dir = mount.namespace_dir(namespace);
        let expected = fixture::texts_in(namespace).len();
        mount.await_ready(&dir, |p| md_files(p).len() >= expected);

        let files = md_files(&dir);
        assert_eq!(
            files.len(),
            expected,
            "{} should hold exactly {expected} record(s), got {files:#?}",
            dir.display()
        );
    }
}

fn reading_a_record_returns_its_text(mount: &Mount) {
    for namespace in NAMESPACES {
        let dir = mount.namespace_dir(namespace);

        let mut want: Vec<String> = fixture::texts_in(namespace)
            .iter()
            .map(|text| text.to_string())
            .collect();
        want.sort();

        let mut got: Vec<String> = md_files(&dir)
            .iter()
            .map(|path| {
                let text = fs::read_to_string(path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                fixture::body(&text).to_string()
            })
            .collect();
        got.sort();

        assert_eq!(
            got,
            want,
            "record contents under {} do not match the fixture",
            dir.display()
        );
    }
}

#[test]
fn minimal_config_mounts_hydrates_and_reads() {
    stash_tests::init_logging();

    let Some(arn) = test_memory_arn() else {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
        return;
    };

    let mut mount = Mount::start(&arn);

    tracing::info!("mount exposes the configured source");
    mount_exposes_the_configured_source(&mut mount);

    tracing::info!("hydration lists one file per seeded record");
    hydration_lists_one_file_per_seeded_record(&mut mount);

    tracing::info!("reading a record returns its text");
    reading_a_record_returns_its_text(&mount);
}
