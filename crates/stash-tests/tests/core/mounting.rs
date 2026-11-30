//! What the export will and will not take over, and what it leaves behind.
//!
//! There is no kernel filesystem in the path any more, so none of this reads
//! `/proc/self/mountinfo`: a mount is live when its files are on disk, and gone
//! when they are not.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::thread::sleep;
use std::time::{Duration, Instant};

use stash_tests::mock_gateway::{MockGateway, Record};
use stash_tests::mount::{Mount, SOURCE, md_files, scratch_dir};
use stash_tests::{init_logging, test_memory_arn};

fn arn() -> Option<String> {
    init_logging();
    let arn = test_memory_arn();
    if arn.is_none() {
        tracing::info!("skipping: STASH_TEST_MEMORY_ARN is not set");
    }
    arn
}

fn running_as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Drop `mount`, and fail if its daemon still runs 60s later. The daemon holds
/// `daemon.lock` while it lives. The open handle keeps the file after the
/// fixture removes its directory.
fn assert_drop_stops_the_daemon(mount: Mount) {
    let lock = fs::File::open(mount.state().join("agentcore-memory/daemon.lock"))
        .expect("open the daemon lock");
    assert!(
        matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)),
        "the daemon should hold its lock before the drop"
    );

    drop(mount);

    let deadline = Instant::now() + Duration::from_secs(60);
    while matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)) {
        assert!(
            Instant::now() < deadline,
            "the daemon was still running 60s after the mount was dropped"
        );
        sleep(Duration::from_millis(200));
    }
}

/// The export creates its target. A missing directory is not an error — it is
/// the ordinary case, since the export wants a directory it alone owns.
#[test]
fn exporting_into_a_missing_directory_creates_it() {
    let Some(arn) = arn() else { return };

    let missing = scratch_dir().join("absent");

    let mut mount = Mount::start_at(&arn, &missing);
    let source = mount.source_dir();
    mount.await_ready(&source, |path| path.is_dir());

    assert!(
        missing.is_dir(),
        "{} should have been created by the export\n--- mount log ---\n{}",
        missing.display(),
        mount.log()
    );
}

/// The export refuses to share its target: it removes exactly its own writes on
/// teardown, and it cannot tell the user's files from its own.
#[test]
fn exporting_into_a_nonempty_directory_is_refused() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(Vec::new());

    let occupied = scratch_dir();
    let theirs = occupied.join("notes.md");
    fs::write(&theirs, "mine, not the export's\n").expect("write a pre-existing file");

    let mut mount = Mount::builder()
        .source(gateway.memory_source("memory"))
        .at(&occupied)
        .start();
    assert_eq!(mount.wait_for_exit(), Some(0), "{}", mount.log());
    mount.await_state("failed");

    let status = mount.status();
    assert!(
        status.text.contains("is not empty"),
        "the status should name the reason:\n{}",
        status.text
    );
    assert!(
        theirs.is_file(),
        "{} should have been left untouched",
        theirs.display()
    );
}

/// A target the export cannot write is a configuration error, caught before
/// anything is materialized.
#[test]
fn exporting_without_write_access_fails() {
    let Some(arn) = arn() else { return };
    if running_as_root() {
        tracing::info!("skipping: root bypasses the mount point permission check");
        return;
    }

    let mount_point = scratch_dir();
    fs::set_permissions(&mount_point, fs::Permissions::from_mode(0o555))
        .expect("drop write access to the mount point");

    let mut mount = Mount::start_at(&arn, &mount_point);
    assert_eq!(mount.wait_for_exit(), Some(0), "{}", mount.log());
    mount.await_state("failed");

    assert!(
        mount.files().is_empty(),
        "a rejected export should materialize nothing\n--- mount log ---\n{}",
        mount.log()
    );
}

/// A second mount from another daemon cannot take over the directory of a live
/// mount. The owner marker of the first mount makes the second one fail, and
/// `delete --remove-data` of the second mount removes no file of the first.
#[test]
fn exporting_onto_a_live_export_is_refused() {
    const NAMESPACE: &str = "/actor/e2e/facts/";
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(vec![Record {
        id: "mem-first".to_string(),
        namespace: NAMESPACE.to_string(),
        text: "The user prefers short status updates.".to_string(),
        listed: true,
        answers: Vec::new(),
    }]);

    let mut first = Mount::builder()
        .source(gateway.memory_source(SOURCE).hydrating(NAMESPACE))
        .start();
    let record = first.namespace_dir(NAMESPACE);
    first.await_ready(&record, |dir| !md_files(dir).is_empty());
    let files = first.files();

    let mut second = Mount::builder()
        .source(gateway.memory_source(SOURCE))
        .at(first.mount_point())
        .start();
    assert_eq!(second.wait_for_exit(), Some(0), "{}", second.log());
    second.await_state("failed");
    let status = second.status();
    assert!(
        status
            .text
            .contains(&format!("belongs to mount {:?}", first.name())),
        "the status should name the mount that owns the directory:\n{}",
        status.text
    );

    let deleted = second.unmount();
    assert_eq!(deleted.code, 0, "{}", deleted.text);
    first.await_state("ready");
    assert_eq!(
        first.files(),
        files,
        "the delete of the second mount should leave each file of the first"
    );
    // `delete` forgets the mount, but the daemon that `create` started still runs.
    assert_drop_stops_the_daemon(second);
}

/// `delete` removes what the export wrote and `status` then says that the
/// mount does not exist.
#[test]
fn delete_removes_the_exported_tree() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::start(&arn);
    let source = mount.source_dir();
    mount.await_ready(&source, |path| path.is_dir());

    let unmount = mount.unmount();
    assert_eq!(unmount.code, 0, "`delete` should exit 0:\n{}", unmount.text);

    assert!(
        !source.exists(),
        "`delete` should remove the exported tree, but it still holds:\n{}\n--- delete ---\n{}",
        mount.tree(),
        unmount.text
    );

    let status = mount.status();
    assert!(
        status.text.contains("does not exist"),
        "`status` should say that the deleted mount does not exist:\n{}",
        status.text
    );
}

/// A killed daemon leaves its durable catalog and projection ownership behind.
/// The replacement daemon reclaims that projection, restores a missing owned
/// file, and never adopts a customer file that appeared beside it.
#[test]
fn a_crashed_daemon_restores_its_owned_projection() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::start(&arn);
    let source = mount.source_dir();
    mount.await_ready(&source, |path| path.is_dir());
    mount.await_state("ready");
    let projected = mount
        .files()
        .into_iter()
        .find(|path| path.extension().is_some_and(|extension| extension == "md"))
        .expect("hydration materializes at least one markdown record");
    let customer_file = mount.mount_point().join("customer-notes.txt");
    fs::write(&customer_file, b"preserve me\n").unwrap();

    mount.crash_daemon();
    fs::remove_file(&projected).expect("remove one owned path while the daemon is down");
    mount.restart_after_crash();
    mount.await_state("ready");

    assert!(
        projected.is_file(),
        "recovery should restore the missing owned file\n--- mount log ---\n{}",
        mount.log()
    );
    assert_eq!(
        fs::read(&customer_file).unwrap(),
        b"preserve me\n",
        "recovery must preserve unknown customer content"
    );

    // Recovery itself is idempotent: a second replacement reclaims the same
    // marker and manifest rather than treating the non-empty projection as new.
    mount.crash_daemon();
    mount.restart_after_crash();
    mount.await_state("ready");
    assert!(projected.is_file());
    assert!(customer_file.is_file());

    let deleted = mount.unmount();
    assert_eq!(deleted.code, 0, "delete failed:\n{}", deleted.text);
    assert!(
        !mount.mount_point().exists(),
        "delete --remove-data removes the mount point with the customer file"
    );
}

/// A cooperative daemon stop suspends the same durable projection used for
/// crash recovery. The next start rebuilds process-local routing and backend
/// state, then reconciles the preserved files.
#[test]
fn a_cleanly_stopped_daemon_restores_its_owned_projection() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::start(&arn);
    let source = mount.source_dir();
    mount.await_ready(&source, |path| path.is_dir());
    mount.await_state("ready");
    let projected = mount
        .files()
        .into_iter()
        .find(|path| path.extension().is_some_and(|extension| extension == "md"))
        .expect("hydration materializes at least one markdown record");
    let customer_file = mount.mount_point().join("customer-notes.txt");
    fs::write(&customer_file, b"preserve me\n").unwrap();
    let search_log_dir = mount.mount_dir().join("logs/search");
    fs::create_dir_all(&search_log_dir).unwrap();
    let search_log = stash_persistence::DailyLog::current_path(&search_log_dir);
    let search_history = b"{\"ts\":1.0,\"scope\":\"agentcore-memory/test\",\"query\":\"survive restart\",\"hits\":0,\"paths\":[]}\n";
    fs::write(&search_log, search_history).unwrap();

    mount.stop_daemon();
    assert!(
        mount.mount_point().join(".strands-stash").is_file(),
        "clean stop preserves projection ownership"
    );
    assert!(
        customer_file.is_file(),
        "clean stop preserves unknown files"
    );
    assert_eq!(
        fs::read(&search_log).unwrap(),
        search_history,
        "clean stop preserves durable search history"
    );
    fs::remove_file(&projected).expect("remove one owned path while the daemon is down");

    mount.restart_daemon();
    mount.await_state("ready");

    assert!(
        projected.is_file(),
        "restart should rebuild the router and restore the missing owned file\n\
         --- mount log ---\n{}",
        mount.log()
    );
    assert_eq!(fs::read(&customer_file).unwrap(), b"preserve me\n");
    assert_eq!(
        fs::read(&search_log).unwrap(),
        search_history,
        "restoration preserves durable search history"
    );

    let deleted = mount.unmount();
    assert_eq!(deleted.code, 0, "delete failed:\n{}", deleted.text);
    assert!(
        !mount.mount_point().exists(),
        "delete --remove-data removes the mount point with the customer file"
    );
}

/// `create` starts the daemon in its own session, so the daemon outlives the
/// `create` process. The fixture must stop the daemon itself.
#[test]
fn dropping_a_mount_stops_its_daemon() {
    let Some(arn) = arn() else { return };

    let mut mount = Mount::start(&arn);
    let source = mount.source_dir();
    mount.await_ready(&source, |path| path.is_dir());

    assert_drop_stops_the_daemon(mount);
}
