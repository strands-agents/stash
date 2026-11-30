use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proptest::prelude::*;
use stash_path::{StashDirPath, StashFilePath};

use super::*;

const OWNER: &str = "test-owner";

fn mtime() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

/// A unique scratch directory and its manifest beside it, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("stash-disk-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        TempDir(path)
    }

    fn join(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    fn mount_dir(&self) -> MountDir {
        MountDir {
            root: self.0.clone(),
            manifest: self.manifest(),
        }
    }

    fn manifest(&self) -> PathBuf {
        self.0.with_extension("projection.json")
    }

    fn manifest_json(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.manifest()).unwrap()).unwrap()
    }

    /// A directory beside the root, which a link below the root can name.
    fn outside(&self) -> PathBuf {
        self.0.with_extension("outside")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        let _ = fs::remove_file(self.manifest());
        let _ = fs::remove_dir_all(self.outside());
    }
}

fn file(path: &str) -> StashFilePath {
    StashFilePath::parse(path).unwrap()
}

fn dir(path: &str) -> StashDirPath {
    StashDirPath::parse(path).unwrap()
}

/// The roots of the sources of each test mount.
fn roots() -> Vec<MountRoot> {
    vec![MountRoot::new(dir("memory")).unwrap()]
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn write_of(bytes: &[u8], kind: Kind) -> Write {
    Write {
        bytes: Arc::from(bytes),
        mtime: mtime(),
        digest: sha(bytes),
        kind,
    }
}

fn writes(files: &[(&str, &[u8], Kind)]) -> Change {
    let mut change = Change::default();
    for (path, bytes, kind) in files {
        change
            .writes
            .insert(file(path), write_of(bytes, kind.clone()));
    }
    change
}

fn record(id: &str) -> Kind {
    Kind::Record { id: id.into() }
}

/// `memory/readme.md` and `memory/notes/a.txt`, two records.
fn sample() -> Change {
    writes(&[
        ("memory/readme.md", b"hello", record("readme")),
        ("memory/notes/a.txt", b"world", record("a")),
    ])
}

fn removal(files: &[&str], dirs: &[&str]) -> Change {
    Change {
        removed_files: files.iter().map(|path| file(path)).collect(),
        removed_dirs: dirs.iter().map(|path| dir(path)).collect(),
        ..Change::default()
    }
}

fn opened(tmp: &TempDir) -> MountDir {
    claim(&tmp.mount_dir(), OWNER, &roots()).expect("an empty directory is taken");
    tmp.mount_dir()
}

/// Apply `change`, and fail when any file of it is not on disk.
fn applied(disk: &MountDir, change: &Change) {
    let applied = apply(disk, change);
    assert_eq!(applied.error, None);
    assert!(applied.missing.is_empty(), "{:?}", applied.missing);
}

fn restored_paths(restored: &Restored) -> Vec<String> {
    let mut paths: Vec<String> = restored
        .files
        .iter()
        .map(|file| file.path.to_string())
        .collect();
    paths.sort();
    paths
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// Each entry under `root`, by its path relative to `root`.
fn paths_under(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_string_lossy();
            found.push(relative.into_owned());
            if path.is_dir() {
                walk(root, &path, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, root, &mut found);
    found.sort();
    found
}

#[test]
fn an_empty_directory_is_taken_and_marked() {
    let tmp = TempDir::new();

    applied(&opened(&tmp), &sample());

    assert_eq!(fs::read_to_string(tmp.join(OWNER_MARKER)).unwrap(), OWNER);
    assert_eq!(fs::read(tmp.join("memory/readme.md")).unwrap(), b"hello");
    assert_eq!(fs::read(tmp.join("memory/notes/a.txt")).unwrap(), b"world");
}

#[test]
fn a_directory_that_does_not_exist_is_made() {
    let tmp = TempDir::new();
    fs::create_dir_all(&tmp.0).unwrap();
    let disk = MountDir {
        root: tmp.join("below/the/mount"),
        manifest: tmp.join("projection.json"),
    };

    claim(&disk, OWNER, &roots()).expect("the directory is made");
    applied(&disk, &sample());

    assert_eq!(
        fs::read(disk.root.join("memory/readme.md")).unwrap(),
        b"hello"
    );
}

#[test]
fn a_directory_of_another_mount_is_refused_and_keeps_its_files() {
    let tmp = TempDir::new();
    applied(&opened(&tmp), &sample());

    let refused = claim(&tmp.mount_dir(), "other", &roots()).expect_err("another mount owns it");

    assert!(
        refused.contains("belongs to mount \"test-owner\""),
        "{refused}"
    );
    assert!(tmp.join("memory/readme.md").is_file(), "its files stay");
}

#[test]
fn a_directory_with_other_files_is_refused_and_keeps_them() {
    let tmp = TempDir::new();
    fs::create_dir_all(&tmp.0).unwrap();
    fs::write(tmp.join("the-customers-file"), b"mine").unwrap();

    let refused = claim(&tmp.mount_dir(), OWNER, &roots()).expect_err("the directory is not ours");

    assert!(refused.contains("is not empty"), "{refused}");
    assert_eq!(fs::read(tmp.join("the-customers-file")).unwrap(), b"mine");
}

#[test]
fn a_stash_file_of_another_tool_is_not_taken_as_an_owner_marker() {
    let tmp = TempDir::new();
    fs::create_dir_all(&tmp.0).unwrap();
    fs::write(tmp.join(".stash"), b"notes").unwrap();

    let refused = claim(&tmp.mount_dir(), OWNER, &roots()).expect_err("the directory is not ours");

    assert!(refused.contains("is not empty"), "{refused}");
    assert_eq!(fs::read(tmp.join(".stash")).unwrap(), b"notes");
}

#[test]
fn a_marker_that_is_a_directory_is_refused_with_a_clear_error() {
    let tmp = TempDir::new();
    fs::create_dir_all(tmp.join(OWNER_MARKER)).unwrap();

    let refused = claim(&tmp.mount_dir(), OWNER, &roots()).expect_err("the marker is a directory");

    assert!(
        refused.contains("is a directory, not a Stash owner marker"),
        "{refused}"
    );
    assert!(tmp.join(OWNER_MARKER).is_dir(), "the directory stays");
}

#[test]
fn a_written_file_keeps_the_mtime_of_its_write_so_a_listing_sorts_by_it() {
    let tmp = TempDir::new();

    applied(&opened(&tmp), &sample());

    let written = fs::metadata(tmp.join("memory/readme.md")).unwrap();
    assert_eq!(written.modified().unwrap(), mtime());
}

#[test]
fn a_write_leaves_no_temporary_file_behind() {
    let tmp = TempDir::new();

    applied(&opened(&tmp), &sample());

    let temps: Vec<String> = paths_under(&tmp.0)
        .into_iter()
        .filter(|path| {
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            stash_persistence::temp_sibling_target(name).is_some()
        })
        .collect();
    assert!(temps.is_empty(), "{temps:?}");
}

#[test]
fn a_file_is_read_only_and_its_directory_is_not() {
    let tmp = TempDir::new();

    applied(&opened(&tmp), &sample());

    assert_eq!(mode_of(&tmp.join("memory/readme.md")), FILE_MODE);
    assert_eq!(mode_of(&tmp.join("memory/notes")), DIR_MODE);
}

#[test]
fn a_write_that_cannot_land_leaves_the_other_files_written() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    // A directory that someone else made, which takes no new file.
    let notes = tmp.join("memory/notes");
    fs::create_dir_all(&notes).unwrap();
    fs::set_permissions(&notes, fs::Permissions::from_mode(0o555)).unwrap();

    let result = apply(&disk, &sample());
    fs::set_permissions(&notes, fs::Permissions::from_mode(DIR_MODE)).unwrap();

    assert!(result.error.is_some(), "the write of a.txt fails");
    assert_eq!(result.missing, [file("memory/notes/a.txt")].into());
    assert_eq!(
        fs::read(tmp.join("memory/readme.md")).unwrap(),
        b"hello",
        "the other file is written"
    );
    let manifest = tmp.manifest_json();
    assert!(
        manifest["files"].get("memory/notes/a.txt").is_none(),
        "a file that is not on disk leaves the manifest"
    );
    assert!(manifest["files"].get("memory/readme.md").is_some());
}

#[test]
fn the_manifest_lists_each_file_with_its_kind_and_digest_and_drops_each_one_it_removes() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);

    applied(&disk, &sample());

    let manifest = tmp.manifest_json();
    let readme = &manifest["files"]["memory/readme.md"];
    assert_eq!(
        readme["kind"],
        serde_json::json!({ "type": "record", "id": "readme" })
    );
    assert_eq!(readme["sha256"], serde_json::json!([hex(&sha(b"hello"))]));
    assert_eq!(
        manifest["dirs"],
        serde_json::json!(["memory", "memory/notes"])
    );

    applied(&disk, &removal(&["memory/notes/a.txt"], &["memory/notes"]));

    let manifest = tmp.manifest_json();
    assert!(manifest["files"].get("memory/notes/a.txt").is_none());
    assert_eq!(manifest["dirs"], serde_json::json!(["memory"]));
}

#[test]
fn a_removed_file_goes_and_a_directory_that_still_holds_one_stays() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(
        &disk,
        &writes(&[
            ("memory/notes/a.txt", b"a", record("a")),
            ("memory/notes/b.txt", b"b", record("b")),
        ]),
    );

    applied(&disk, &removal(&["memory/notes/a.txt"], &["memory/notes"]));

    assert!(!tmp.join("memory/notes/a.txt").exists());
    assert!(tmp.join("memory/notes/b.txt").is_file());
}

#[test]
fn a_removal_that_empties_nested_directories_removes_each_of_them() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(
        &disk,
        &writes(&[("memory/actors/andy/sessions/a.md", b"a", record("a"))]),
    );

    applied(
        &disk,
        &removal(
            &["memory/actors/andy/sessions/a.md"],
            &[
                "memory/actors",
                "memory/actors/andy",
                "memory/actors/andy/sessions",
            ],
        ),
    );

    assert_eq!(paths_under(&tmp.0), [OWNER_MARKER, "memory"]);
}

#[test]
fn a_removal_of_a_path_that_is_already_gone_is_not_an_error() {
    let tmp = TempDir::new();

    applied(&opened(&tmp), &removal(&["memory/never-written.md"], &[]));
}

#[test]
fn a_path_that_holds_what_someone_else_made_is_not_written_or_removed() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    fs::create_dir_all(tmp.join("memory")).unwrap();
    fs::write(tmp.join("memory/readme.md"), b"mine").unwrap();

    let result = apply(&disk, &sample());

    assert_eq!(result.error, None);
    assert_eq!(result.missing, [file("memory/readme.md")].into());
    assert_eq!(fs::read(tmp.join("memory/readme.md")).unwrap(), b"mine");
    assert_eq!(fs::read(tmp.join("memory/notes/a.txt")).unwrap(), b"world");
    applied(&disk, &removal(&["memory/readme.md"], &[]));
    assert_eq!(fs::read(tmp.join("memory/readme.md")).unwrap(), b"mine");
}

#[test]
fn a_file_that_someone_changed_is_not_replaced_or_removed_and_leaves_the_manifest() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let readme = tmp.join("memory/readme.md");
    fs::set_permissions(&readme, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&readme, b"edited").unwrap();

    let result = apply(
        &disk,
        &writes(&[("memory/readme.md", b"refreshed", record("readme"))]),
    );

    assert_eq!(result.missing, [file("memory/readme.md")].into());
    assert_eq!(fs::read(&readme).unwrap(), b"edited");
    assert!(
        tmp.manifest_json()["files"]
            .get("memory/readme.md")
            .is_none(),
        "the file is no longer the mount's"
    );
}

#[test]
fn a_restart_keeps_each_record_and_snapshot_without_writing_it_again() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(
        &disk,
        &writes(&[
            ("memory/a.md", b"a", record("a")),
            ("memory/_tools_results/t/1/out.json", b"{}", Kind::Snapshot),
        ]),
    );
    let before = fs::metadata(tmp.join("memory/a.md")).unwrap().ino();

    let restored = claim(&disk, OWNER, &roots()).unwrap();

    assert_eq!(
        restored_paths(&restored),
        ["memory/_tools_results/t/1/out.json", "memory/a.md"]
    );
    let kept = restored
        .files
        .iter()
        .find(|kept| kept.path == file("memory/a.md"))
        .unwrap();
    assert_eq!(kept.kind, record("a"));
    assert_eq!(kept.digest, sha(b"a"));
    assert_eq!(kept.mtime, mtime());
    assert_eq!(
        fs::metadata(tmp.join("memory/a.md")).unwrap().ino(),
        before,
        "the file is the same file, not one written again"
    );
}

#[test]
fn a_restart_removes_virtual_files_and_the_files_of_a_source_that_is_gone() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(
        &disk,
        &writes(&[
            ("_sources/memory.md", b"page", Kind::Virtual),
            ("memory/a.md", b"a", record("a")),
            ("web/hit.md", b"hit", record("hit")),
        ]),
    );

    let restored = claim(&disk, OWNER, &roots()).unwrap();

    assert_eq!(restored_paths(&restored), ["memory/a.md"]);
    assert_eq!(
        paths_under(&tmp.0),
        [OWNER_MARKER, "memory", "memory/a.md"],
        "each other file and each directory that it emptied goes"
    );
}

#[test]
fn a_restart_leaves_each_file_that_someone_else_made_or_changed() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(
        &disk,
        &writes(&[
            ("memory/a.md", b"a", record("a")),
            ("memory/_tools_results/t/1/out.json", b"{}", Kind::Snapshot),
        ]),
    );
    fs::write(tmp.join("mine.txt"), b"mine").unwrap();
    let result = tmp.join("memory/_tools_results/t/1/out.json");
    fs::set_permissions(&result, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&result, b"annotated").unwrap();

    let restored = claim(&disk, OWNER, &roots()).unwrap();

    assert_eq!(restored_paths(&restored), ["memory/a.md"]);
    assert_eq!(fs::read(tmp.join("mine.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(&result).unwrap(), b"annotated");
}

#[test]
fn a_write_that_a_crash_stopped_leaves_the_old_or_the_new_bytes_as_the_mounts() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &writes(&[("memory/a.md", b"old", record("a"))]));
    // A daemon that saved the new digest, and stopped before the rename.
    let mut manifest = tmp.manifest_json();
    manifest["files"]["memory/a.md"]["sha256"]
        .as_array_mut()
        .unwrap()
        .push(hex(&sha(b"new")).into());
    fs::write(tmp.manifest(), manifest.to_string()).unwrap();

    let restored = claim(&disk, OWNER, &roots()).unwrap();

    assert_eq!(restored_paths(&restored), ["memory/a.md"]);
    assert_eq!(
        tmp.manifest_json()["files"]["memory/a.md"]["sha256"],
        serde_json::json!([hex(&sha(b"old"))]),
        "the manifest keeps only the bytes that are on disk"
    );
}

#[test]
fn a_path_in_the_manifest_that_the_disk_does_not_have_is_not_an_error() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    fs::remove_file(tmp.join("memory/notes/a.txt")).unwrap();

    let restored = claim(&disk, OWNER, &roots()).unwrap();

    assert_eq!(restored_paths(&restored), ["memory/readme.md"]);
    remove(&disk, OWNER).expect("the cleanup finds nothing left to remove");
    assert!(!tmp.0.exists());
}

#[test]
fn a_manifest_with_a_path_outside_the_directory_fails_a_start_and_a_removal_keeps_that_file() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let outside = tmp.0.with_extension("outside");
    fs::write(&outside, b"keep").unwrap();
    let name = outside.file_name().unwrap().to_str().unwrap();
    let mut manifest = tmp.manifest_json();
    manifest["files"][format!("../{name}")] = manifest["files"]["memory/readme.md"].clone();
    fs::write(tmp.manifest(), manifest.to_string()).unwrap();

    let refused = claim(&disk, OWNER, &roots()).expect_err("the manifest leaves the directory");
    assert!(refused.contains("is not a path in the mount"), "{refused}");

    remove(&disk, OWNER).expect("a removal can finish");

    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    assert!(!tmp.0.exists());
    fs::remove_file(outside).unwrap();
}

#[test]
fn a_cleanup_removes_the_directory_and_everything_that_the_mount_made() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());

    remove(&disk, OWNER).unwrap();

    assert!(!tmp.0.exists());
}

#[test]
fn a_removal_takes_each_file_that_someone_else_made_and_follows_no_link_out_of_the_directory() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(
        &disk,
        &writes(&[("local/memories/a.md", b"a note", Kind::Virtual)]),
    );
    fs::create_dir_all(tmp.join("local/scratchpad")).unwrap();
    fs::write(tmp.join("local/scratchpad/draft.md"), b"mine").unwrap();
    fs::write(tmp.join("mine.txt"), b"mine").unwrap();
    let outside = tmp.0.with_extension("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    std::os::unix::fs::symlink(&outside, tmp.join("link")).unwrap();

    remove(&disk, OWNER).unwrap();

    assert!(!tmp.0.exists());
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn a_removal_that_fails_keeps_the_marker_so_that_it_can_run_again() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let locked = tmp.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("mine.txt"), b"mine").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    let failed = remove(&disk, OWNER);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(failed.is_err(), "a file that cannot go fails the removal");
    assert!(tmp.join(OWNER_MARKER).is_file());
    remove(&disk, OWNER).unwrap();
    assert!(!tmp.0.exists());
}

#[test]
fn a_cleanup_of_a_directory_that_is_already_gone_is_not_an_error() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    fs::remove_dir_all(&tmp.0).unwrap();

    remove(&disk, OWNER).expect("a directory that is already gone is removed");
}

#[test]
fn a_removal_by_another_mount_removes_nothing_and_finishes() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());

    remove(&disk, "other").expect("another mount wrote nothing here");
    assert!(tmp.join("memory/readme.md").is_file());
    assert!(tmp.join(OWNER_MARKER).is_file());

    remove(&disk, OWNER).expect("its own mount removes it");
    assert!(!tmp.0.exists());
}

#[test]
fn a_file_is_not_written_when_the_manifest_cannot_take_it_first() {
    let tmp = TempDir::new();
    opened(&tmp);
    // A manifest whose folder is gone: its save before the write fails.
    let disk = MountDir {
        root: tmp.0.clone(),
        manifest: tmp.join("gone/projection.json"),
    };

    let result = apply(&disk, &sample());

    assert!(result.error.is_some());
    assert_eq!(result.missing.len(), 2);
    assert!(!tmp.join("memory/readme.md").exists());
}

#[test]
fn a_directory_with_no_marker_is_nothing_to_remove() {
    let tmp = TempDir::new();

    remove(&tmp.mount_dir(), OWNER)
        .expect("a mount point that was never written has nothing to remove");
}

#[test]
fn a_restart_removes_a_temporary_file_that_a_crash_left_and_keeps_a_file_of_someone_else() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let left = tmp.join("memory/notes/.a.txt.123.456.7.tmp");
    fs::write(&left, b"half").unwrap();
    fs::write(tmp.join(".draft.tmp"), b"mine").unwrap();

    claim(&disk, OWNER, &roots()).unwrap();

    assert!(!left.exists(), "the leftover of a write goes");
    assert_eq!(fs::read(tmp.join(".draft.tmp")).unwrap(), b"mine");
}

#[test]
fn a_restart_removes_only_the_temporary_files_of_files_that_the_manifest_lists() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    // A crash in the first write of memory/new.md: the manifest has its
    // digest, and the disk has only the temporary file.
    let mut manifest = tmp.manifest_json();
    manifest["files"]["memory/new.md"] = manifest["files"]["memory/readme.md"].clone();
    fs::write(tmp.manifest(), manifest.to_string()).unwrap();
    let left = tmp.join("memory/.new.md.123.456.7.tmp");
    fs::write(&left, b"half").unwrap();
    let mine = tmp.join("memory/notes/.mine.md.123.456.7.tmp");
    fs::write(&mine, b"mine").unwrap();
    let folder = tmp.join("memory/.readme.md.123.456.7.tmp");
    fs::create_dir_all(&folder).unwrap();

    claim(&disk, OWNER, &roots()).unwrap();

    assert!(!left.exists(), "the leftover of a write of the mount goes");
    assert_eq!(
        fs::read(&mine).unwrap(),
        b"mine",
        "the manifest has no mine.md"
    );
    assert!(folder.is_dir(), "a write leaves no folder");
}

/// Move the folder `rel` of the mount to [`TempDir::outside`], give it mode
/// 0700, and put a link to it in its place.
fn moved_behind_a_link(tmp: &TempDir, rel: &str) -> PathBuf {
    let outside = tmp.outside();
    fs::rename(tmp.join(rel), &outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&outside, tmp.join(rel)).unwrap();
    outside
}

#[test]
fn a_path_below_a_link_is_someone_elses_and_nothing_outside_the_root_changes() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let outside = moved_behind_a_link(&tmp, "memory/notes");
    let mut change = writes(&[("memory/notes/b.txt", b"new", record("b"))]);
    change.removed_files.insert(file("memory/notes/a.txt"));

    let result = apply(&disk, &change);

    assert_eq!(result.error, None);
    assert_eq!(result.missing, [file("memory/notes/b.txt")].into());
    assert!(
        tmp.manifest_json()["files"]
            .get("memory/notes/a.txt")
            .is_none(),
        "the file behind the link leaves the manifest"
    );
    assert_eq!(paths_under(&outside), ["a.txt"], "no file goes or comes");
    assert_eq!(mode_of(&outside), 0o700, "the mode stays");
}

#[test]
fn a_restart_and_a_cleanup_remove_nothing_behind_a_link() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let outside = moved_behind_a_link(&tmp, "memory/notes");
    fs::write(outside.join(".a.txt.123.456.7.tmp"), b"half").unwrap();

    claim(&disk, OWNER, &roots()).expect("a link does not stop the start");
    remove(&disk, OWNER).expect("the cleanup takes the link away");

    assert_eq!(paths_under(&outside), [".a.txt.123.456.7.tmp", "a.txt"]);
}

/// The files and the folders of the stateful test below.
const FILES: [&str; 4] = [
    "memory/a.md",
    "memory/notes/b.md",
    "memory/notes/deep/c.md",
    "_sources/x.md",
];
const DIRS: [&str; 4] = ["memory", "memory/notes", "memory/notes/deep", "_sources"];

/// One step of Stash, or of someone else who works in the mount directory.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Stash writes `FILES[i]`.
    Write(usize),
    /// Stash removes `FILES[i]`, and each folder above it that this empties.
    Remove(usize),
    Restart,
    /// Someone writes their own bytes at `FILES[i]`.
    Theirs(usize),
    /// Someone puts a link to the outside directory in place of `DIRS[i]`.
    Link(usize),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (0..FILES.len()).prop_map(Step::Write),
        (0..FILES.len()).prop_map(Step::Remove),
        Just(Step::Restart),
        (0..FILES.len()).prop_map(Step::Theirs),
        (0..DIRS.len()).prop_map(Step::Link),
    ]
}

/// The bytes that Stash writes at `FILES[i]`.
fn stash_bytes(i: usize) -> Vec<u8> {
    format!("stash {i}").into_bytes()
}

fn kind_of(i: usize) -> Kind {
    if FILES[i].starts_with("_sources/") {
        Kind::Virtual
    } else {
        record(&format!("r{i}"))
    }
}

/// Whether a part of `rel` below `root` is a symbolic link.
fn through_link(root: &Path, rel: &str) -> bool {
    let mut path = root.to_path_buf();
    Path::new(rel).components().any(|part| {
        path.push(part);
        fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

/// The mode of `dir`, and each entry under it with its mode and bytes.
fn snapshot(dir: &Path) -> Vec<(String, u32, Option<Vec<u8>>)> {
    let mut entries = vec![(String::new(), mode_of(dir), None)];
    for rel in paths_under(dir) {
        let path = dir.join(&rel);
        entries.push((rel, mode_of(&path), fs::read(&path).ok()));
    }
    entries
}

/// An outside directory that holds a copy of each file of `FILES` with the
/// bytes of Stash, and a temporary file of each one, as if someone moved
/// the folders of the mount there.
fn outside_with_copies(tmp: &TempDir) -> PathBuf {
    let outside = tmp.outside();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.md"), b"keep").unwrap();
    // Empty folders with the names of folders of the mount.
    fs::create_dir_all(outside.join("notes/deep")).unwrap();
    for (i, rel) in FILES.iter().enumerate() {
        let name = Path::new(rel).file_name().unwrap().to_str().unwrap();
        fs::write(outside.join(name), stash_bytes(i)).unwrap();
        fs::write(outside.join(format!(".{name}.1.2.3.tmp")), b"half").unwrap();
    }
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
    outside
}

/// Do `step` to the mount directory of `tmp`, and return the error of a
/// step of Stash. Someone else keeps each file that they write in `theirs`,
/// and acts only below the root.
fn take(
    tmp: &TempDir,
    disk: &MountDir,
    theirs: &mut BTreeMap<PathBuf, Vec<u8>>,
    step: Step,
) -> Result<(), String> {
    match step {
        Step::Write(i) => {
            let change = writes(&[(FILES[i], &stash_bytes(i), kind_of(i))]);
            return apply(disk, &change).error.map_or(Ok(()), Err);
        }
        Step::Remove(i) => {
            let dirs: Vec<String> = ancestors(file(FILES[i]).parent())
                .map(|dir| dir.to_string())
                .collect();
            let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
            return apply(disk, &removal(&[FILES[i]], &dirs))
                .error
                .map_or(Ok(()), Err);
        }
        Step::Restart => return claim(disk, OWNER, &roots()).map(|_| ()),
        Step::Theirs(i) => {
            let path = tmp.join(FILES[i]);
            if through_link(&tmp.0, FILES[i]) {
                return Ok(());
            }
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if path.exists() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            fs::write(&path, b"theirs").unwrap();
            theirs.insert(path, b"theirs".to_vec());
        }
        Step::Link(i) => {
            let path = tmp.join(DIRS[i]);
            if through_link(&tmp.0, DIRS[i]) || path.is_file() || !path.parent().unwrap().is_dir() {
                return Ok(());
            }
            // Someone takes the folder away first, with their files in it.
            let _ = fs::remove_dir_all(&path);
            theirs.retain(|file, _| !file.starts_with(&path));
            std::os::unix::fs::symlink(tmp.outside(), &path).unwrap();
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn whatever_someone_else_does_each_step_works_and_changes_nothing_of_theirs_or_outside_the_root(
        steps in prop::collection::vec(step(), 1..24),
    ) {
        let tmp = TempDir::new();
        let disk = opened(&tmp);
        let outside = outside_with_copies(&tmp);
        let before = snapshot(&outside);
        let mut theirs = BTreeMap::new();

        for step in steps {
            let done = take(&tmp, &disk, &mut theirs, step);

            prop_assert_eq!(done, Ok(()), "{:?}", step);
            prop_assert_eq!(&snapshot(&outside), &before, "after {:?}", step);
            for (path, bytes) in &theirs {
                prop_assert_eq!(fs::read(path).ok(), Some(bytes.clone()), "{}", path.display());
            }
        }
        // The cleanup takes the files of someone else too, and nothing outside.
        prop_assert_eq!(remove(&disk, OWNER), Ok(()));
        prop_assert_eq!(&snapshot(&outside), &before, "after the cleanup");
    }
}

fn word_list(list: &[&str]) -> crate::Words {
    list.iter().map(|word| Arc::<str>::from(*word)).collect()
}

#[test]
fn the_manifest_keeps_each_keyword_once_and_a_restart_gives_each_file_its_own() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    let mut change = sample();
    change
        .words
        .insert(file("memory/readme.md"), word_list(&["kafka", "retry"]));
    change
        .words
        .insert(file("memory/notes/a.txt"), word_list(&["retry", "backoff"]));
    applied(&disk, &change);

    let json = tmp.manifest_json();
    let table: Vec<&str> = json["words"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap())
        .collect();
    assert_eq!(table.len(), 3, "a shared word is stored once: {table:?}");

    let restored = claim(&tmp.mount_dir(), OWNER, &roots()).unwrap();
    let words_of = |path: &str| -> Vec<String> {
        restored
            .files
            .iter()
            .find(|restored| restored.path.to_string() == path)
            .map(|restored| restored.words.iter().map(|word| word.to_string()).collect())
            .unwrap_or_default()
    };
    assert_eq!(words_of("memory/readme.md"), ["kafka", "retry"]);
    assert_eq!(words_of("memory/notes/a.txt"), ["retry", "backoff"]);
}

#[test]
fn a_word_that_no_file_holds_leaves_the_manifest() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    let mut change = sample();
    change
        .words
        .insert(file("memory/readme.md"), word_list(&["kafka"]));
    applied(&disk, &change);
    applied(&disk, &removal(&["memory/readme.md"], &[]));

    let json = tmp.manifest_json();
    assert!(json.get("words").is_none(), "{json}");
}

#[test]
fn a_manifest_from_before_keywords_still_restores_its_files() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &sample());
    let mut json = tmp.manifest_json();
    json.as_object_mut().unwrap().remove("words");
    for entry in json["files"].as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("words");
    }
    fs::write(tmp.manifest(), serde_json::to_vec(&json).unwrap()).unwrap();

    let restored = claim(&tmp.mount_dir(), OWNER, &roots()).unwrap();
    assert_eq!(
        restored_paths(&restored),
        ["memory/notes/a.txt", "memory/readme.md"]
    );
    assert!(restored.files.iter().all(|file| file.words.is_empty()));
}

/// A page of the mount, two records and a tool result of `memory`, and a
/// record of `web`.
fn two_sources() -> Change {
    writes(&[
        ("_sources/memory.md", b"page", Kind::Virtual),
        ("memory/a.md", b"a", record("a")),
        ("memory/notes/b.md", b"b", record("b")),
        ("memory/_tools_results/t/1/out.json", b"{}", Kind::Snapshot),
        ("web/hit.md", b"hit", record("hit")),
    ])
}

#[test]
fn the_files_under_each_root_are_counted_as_records_and_snapshots() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &two_sources());
    let roots = [dir("memory"), dir("web")].map(|root| MountRoot::new(root).unwrap());

    assert_eq!(
        files_under(&tmp.manifest(), &roots),
        Ok(vec![
            Counts {
                records: 2,
                snapshots: 1
            },
            Counts {
                records: 1,
                snapshots: 0
            },
        ])
    );
}

#[test]
fn a_removal_of_roots_takes_only_their_files_and_keeps_a_file_that_someone_changed() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &two_sources());
    let edited = tmp.join("memory/notes/b.md");
    fs::set_permissions(&edited, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&edited, b"edited").unwrap();

    remove_roots(&disk, "other", &roots()).unwrap();
    assert!(
        tmp.join("memory/a.md").is_file(),
        "another mount removes nothing"
    );
    remove_roots(&disk, OWNER, &roots()).unwrap();

    assert_eq!(
        paths_under(&tmp.0),
        [
            OWNER_MARKER,
            "_sources",
            "_sources/memory.md",
            "memory",
            "memory/notes",
            "memory/notes/b.md",
            "web",
            "web/hit.md",
        ]
    );
    assert_eq!(fs::read(&edited).unwrap(), b"edited");
    let listed: Vec<String> = tmp.manifest_json()["files"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        listed,
        ["_sources/memory.md", "web/hit.md"],
        "each file under the root leaves the manifest"
    );
}

#[test]
fn a_removal_of_roots_that_stopped_part_of_the_way_finishes_when_it_runs_again() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &two_sources());
    // A run that removed this file, and stopped before it saved the manifest.
    fs::remove_file(tmp.join("memory/a.md")).unwrap();

    remove_roots(&disk, OWNER, &roots()).unwrap();
    let (files, manifest) = (paths_under(&tmp.0), tmp.manifest_json());
    remove_roots(&disk, OWNER, &roots()).unwrap();

    assert_eq!(
        files,
        [
            OWNER_MARKER,
            "_sources",
            "_sources/memory.md",
            "web",
            "web/hit.md"
        ]
    );
    assert_eq!(paths_under(&tmp.0), files, "a second run removes nothing");
    assert_eq!(tmp.manifest_json(), manifest);
}

#[test]
fn a_removal_of_roots_removes_nothing_behind_a_link() {
    let tmp = TempDir::new();
    let disk = opened(&tmp);
    applied(&disk, &two_sources());
    let outside = moved_behind_a_link(&tmp, "memory/notes");

    remove_roots(&disk, OWNER, &roots()).unwrap();

    assert_eq!(paths_under(&outside), ["b.md"], "no file goes");
    assert!(
        tmp.manifest_json()["files"]
            .get("memory/notes/b.md")
            .is_none(),
        "the file behind the link leaves the manifest"
    );
}
