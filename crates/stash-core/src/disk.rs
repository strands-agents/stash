//! The mount directory, and its manifest: each file and directory that
//! Stash wrote there, with what each file holds and its SHA-256.
//! Stash removes or replaces a file only while its bytes are still the
//! ones it wrote. A file that someone else made or changed is theirs:
//! Stash takes it out of the manifest and leaves it, through a restart.
//! Only [`remove`] takes it, with the whole directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stash_path::{MountRoot, StashDirPath, StashFilePath};
use stash_persistence::WriteOptions;

use crate::index::{Change, Kind, Restored, RestoredFile, Words, Write, ancestors};

const DIR_MODE: u32 = 0o755;

const FILE_MODE: u32 = 0o444;

/// Names the mount that owns the directory.
const OWNER_MARKER: &str = ".strands-stash";

/// The directory of a mount, and the manifest of what Stash wrote in it.
#[derive(Clone, Debug)]
pub struct MountDir {
    pub root: PathBuf,
    /// Outside `root`, so that a reader of the mount does not see it.
    pub manifest: PathBuf,
}

/// The file at [`MountDir::manifest`]. Each path is relative to the root.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Manifest {
    files: BTreeMap<String, Entry>,
    /// Each directory that Stash made.
    dirs: BTreeSet<String>,
    /// Each keyword that an entry holds, once, so that a word that many files
    /// share is stored one time. [`Entry::words`] are places in this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    words: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    kind: Kind,
    /// The hex SHA-256 of the bytes that Stash wrote. While a write is in
    /// flight, also the one of the bytes that it replaces, so that a crash
    /// leaves the file Stash's either way.
    sha256: Vec<String>,
    /// When Stash wrote the file, in Unix seconds.
    written_at: u64,
    /// The keywords of the file, newest first, as places in [`Manifest::words`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    words: Vec<u32>,
}

/// Who holds a path, by what is on disk at it.
enum Holder {
    Nobody,
    /// Stash: the bytes are ones that it wrote.
    Mount {
        digest: [u8; 32],
        len: usize,
        mtime: SystemTime,
    },
    /// Someone else made or changed what is at the path.
    Someone,
}

/// What [`apply`] did with a [`Change`].
#[derive(Debug, Default)]
pub(crate) struct Applied {
    /// Each file of the change that is not on disk as the change wants: its
    /// path holds what someone else made, or its write failed.
    pub(crate) missing: BTreeSet<StashFilePath>,
    pub(crate) error: Option<String>,
}

impl Applied {
    fn failed(change: &Change, error: String) -> Self {
        Applied {
            missing: change.writes.keys().cloned().collect(),
            error: Some(error),
        }
    }
}

/// Take the directory of `dir` for mount `owner`, and return what the last run
/// of the mount left there, still as it wrote it.
///
/// A directory that does not exist is made. In one that holds the marker of
/// `owner`, each record and snapshot under one of `roots` stays. Each other
/// file of the mount goes: a virtual file, which the start makes again, and a
/// file of a source that the config no longer has. Anything else is refused.
pub fn claim(dir: &MountDir, owner: &str, roots: &[MountRoot]) -> Result<Restored, String> {
    let root = &dir.root;
    let restored = match marked_owner(root)? {
        Some(marked) if marked == owner => restore(dir, roots)?,
        Some(marked) => {
            return Err(format!(
                "{} belongs to mount {marked:?}; run `stash delete {marked} \
                 --remove-data`, or choose another mount_point",
                root.display()
            ));
        }
        None if is_empty(root)? => {
            fs::create_dir_all(root).map_err(|error| io_error(root, error))?;
            save(&dir.manifest, &Manifest::default())?;
            Restored::default()
        }
        None => {
            return Err(format!(
                "{} is not empty, and no Stash mount owns it; choose an empty \
                 mount_point",
                root.display()
            ));
        }
    };
    let marker = root.join(OWNER_MARKER);
    fs::write(&marker, owner.as_bytes()).map_err(|error| io_error(&marker, error))?;
    Ok(restored)
}

/// Remove the directory of `dir` with each file in it, also each file that
/// someone else made, when the marker names mount `owner`. A directory with no
/// marker, or with the marker of another mount, stays, because [`claim`] did
/// not take it for `owner`. A link in it is removed, and not followed.
pub fn remove(dir: &MountDir, owner: &str) -> Result<(), String> {
    let root = &dir.root;
    if marked_owner(root)?.as_deref() != Some(owner) {
        return Ok(());
    }
    // The marker goes last, so that a removal that stops can run again.
    for entry in fs::read_dir(root).map_err(|error| io_error(root, error))? {
        let entry = entry.map_err(|error| io_error(root, error))?;
        if entry.file_name() == OWNER_MARKER {
            continue;
        }
        let path = entry.path();
        let removed = match entry.file_type() {
            Ok(kind) if kind.is_dir() => fs::remove_dir_all(&path),
            _ => fs::remove_file(&path),
        };
        removed.map_err(|error| io_error(&path, error))?;
    }
    remove_file(root, OWNER_MARKER)?;
    fs::remove_dir(root).map_err(|error| io_error(root, error))
}

/// The files of one source root that a manifest lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub records: usize,
    /// The files that no fetch can make again, such as tool results.
    pub snapshots: usize,
}

/// The records and the snapshots that the manifest at `manifest` lists under
/// each of `roots`, in the order of `roots`.
pub fn files_under(manifest: &Path, roots: &[MountRoot]) -> Result<Vec<Counts>, String> {
    let manifest = load(manifest)?;
    let mut counts = vec![Counts::default(); roots.len()];
    for (rel, entry) in &manifest.files {
        let Some(count) = root_of(roots, rel).and_then(|root| counts.get_mut(root)) else {
            continue;
        };
        match entry.kind {
            Kind::Record { .. } => count.records += 1,
            Kind::Snapshot => count.snapshots += 1,
            Kind::Virtual => {}
        }
    }
    Ok(counts)
}

/// Remove each file of mount `owner` under one of `roots` that is still as
/// Stash wrote it, and each directory under them that this empties. Each file under `roots` leaves the
/// manifest, also one that someone else changed, which stays on disk. A file
/// whose removal fails stays in the manifest, so that a second run removes it.
pub fn remove_roots(dir: &MountDir, owner: &str, roots: &[MountRoot]) -> Result<(), String> {
    let root = &dir.root;
    if marked_owner(root)?.as_deref() != Some(owner) {
        return Ok(());
    }
    let mut manifest = load(&dir.manifest)?;
    let mut gone = Vec::new();
    let mut first_error = None;
    for (rel, entry) in &manifest.files {
        if root_of(roots, rel).is_none() {
            continue;
        }
        let removed = match holder(root, rel, entry) {
            Ok(Holder::Mount { .. }) => remove_file(root, rel),
            Ok(Holder::Nobody | Holder::Someone) => Ok(()),
            Err(error) => Err(error),
        };
        match removed {
            Ok(()) => gone.push(rel.clone()),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    for rel in gone {
        manifest.files.remove(&rel);
    }
    compact_words(&mut manifest);
    let dirs: BTreeSet<String> = manifest
        .dirs
        .iter()
        .filter(|rel| {
            StashDirPath::parse(rel)
                .is_ok_and(|path| roots.iter().any(|root| root.strip_dir(&path).is_some()))
        })
        .cloned()
        .collect();
    remove_dirs(root, &dirs, &mut manifest.dirs)?;
    save(&dir.manifest, &manifest)?;
    first_error.map_or(Ok(()), Err)
}

/// The place in `roots` of the root that holds the file `rel` of a manifest.
fn root_of(roots: &[MountRoot], rel: &str) -> Option<usize> {
    let path = StashFilePath::parse(rel).ok()?;
    roots
        .iter()
        .position(|root| root.strip_dir(path.parent()).is_some())
}

/// Write `change` into the directory that [`claim`] took. A file of the
/// change whose path holds what someone else made or changed is not written
/// or removed, and leaves the manifest.
pub(crate) fn apply(dir: &MountDir, change: &Change) -> Applied {
    let root = &dir.root;
    let mut manifest = match load(&dir.manifest) {
        Ok(manifest) => manifest,
        Err(error) => return Applied::failed(change, error),
    };
    let mut theirs = BTreeSet::new();
    for path in change.writes.keys().chain(&change.removed_files) {
        let rel = path.to_string();
        match holder_of(root, &rel, &manifest) {
            Ok(Holder::Someone) => {
                manifest.files.remove(&rel);
                theirs.insert(path.clone());
            }
            Ok(Holder::Nobody | Holder::Mount { .. }) => {}
            Err(error) => return Applied::failed(change, error),
        }
    }
    let mut dirs = BTreeSet::new();
    for dir in &change.dirs {
        dirs.extend(ancestors(dir));
    }
    for path in change.writes.keys() {
        dirs.extend(ancestors(path.parent()));
    }
    let added_dirs: Vec<String> = dirs
        .iter()
        .map(ToString::to_string)
        .filter(|rel| !manifest.dirs.contains(rel) && !exists(&root.join(rel)))
        .collect();
    // The manifest takes each new digest and directory before the disk does,
    // so that after a crash the next start still knows them as Stash's.
    if !change.writes.is_empty() || !added_dirs.is_empty() {
        manifest.dirs.extend(added_dirs.iter().cloned());
        accept(&mut manifest, change, &theirs);
        if let Err(error) = save(&dir.manifest, &manifest) {
            return Applied::failed(change, error);
        }
    }
    let mut applied = Applied::default();
    if let Err(error) = make_dirs(root, &dirs, &manifest.dirs) {
        applied.error = Some(error);
    }
    for (path, write) in &change.writes {
        if theirs.contains(path) {
            applied.missing.insert(path.clone());
            continue;
        }
        let rel = path.to_string();
        let written = write_file(root, &rel, write);
        settle(&mut manifest, &rel, write, written.is_ok());
        if let Err(error) = written {
            applied.missing.insert(path.clone());
            applied.error.get_or_insert(error);
        }
    }
    for path in change
        .removed_files
        .iter()
        .filter(|path| !theirs.contains(*path))
    {
        let rel = path.to_string();
        match remove_file(root, &rel) {
            Ok(()) => {
                manifest.files.remove(&rel);
            }
            Err(error) => {
                applied.error.get_or_insert(error);
            }
        }
    }
    let removable: BTreeSet<String> = change
        .removed_dirs
        .iter()
        .map(ToString::to_string)
        .filter(|rel| manifest.dirs.contains(rel))
        .collect();
    if let Err(error) = remove_dirs(root, &removable, &mut manifest.dirs) {
        applied.error.get_or_insert(error);
    }
    for rel in &added_dirs {
        if !exists(&root.join(rel)) {
            manifest.dirs.remove(rel);
        }
    }
    for (path, words) in change
        .words
        .iter()
        .filter(|(path, _)| !theirs.contains(*path))
    {
        set_words(&mut manifest, &path.to_string(), words);
    }
    compact_words(&mut manifest);
    if let Err(error) = save(&dir.manifest, &manifest) {
        applied.error.get_or_insert(error);
    }
    applied
}

/// Make the manifest take the digest of each write of `change` that is not
/// `theirs`, next to the digest of the bytes that it replaces.
fn accept(manifest: &mut Manifest, change: &Change, theirs: &BTreeSet<StashFilePath>) {
    let written_at = unix(SystemTime::now());
    for (path, write) in &change.writes {
        if theirs.contains(path) {
            continue;
        }
        let entry = manifest
            .files
            .entry(path.to_string())
            .or_insert_with(|| Entry {
                kind: write.kind.clone(),
                sha256: Vec::new(),
                written_at,
                words: Vec::new(),
            });
        let digest = hex(&write.digest);
        if !entry.sha256.contains(&digest) {
            entry.sha256.push(digest);
        }
        entry.kind = write.kind.clone();
        entry.written_at = written_at;
    }
}

/// Keep in the manifest only the digest that the file at `rel` holds after
/// its write: the new one, or when the write failed, the one before it.
fn settle(manifest: &mut Manifest, rel: &str, write: &Write, written: bool) {
    let Some(entry) = manifest.files.get_mut(rel) else {
        return;
    };
    let digest = hex(&write.digest);
    if written {
        entry.sha256 = vec![digest];
    } else {
        entry.sha256.retain(|other| *other != digest);
        if entry.sha256.is_empty() {
            manifest.files.remove(rel);
        }
    }
}

/// Make each directory of `dirs` that the mount made. A directory that
/// someone else made keeps its mode, and one that a symbolic link reaches is
/// not made.
fn make_dirs(
    root: &Path,
    dirs: &BTreeSet<StashDirPath>,
    owned: &BTreeSet<String>,
) -> Result<(), String> {
    let mut first_error = None;
    for rel in dirs.iter().map(ToString::to_string) {
        if !owned.contains(&rel) {
            continue;
        }
        let Ok(dir) = below(root, &rel) else {
            continue;
        };
        let made = fs::create_dir_all(&dir)
            .and_then(|()| fs::set_permissions(&dir, fs::Permissions::from_mode(DIR_MODE)));
        if let Err(error) = made {
            first_error.get_or_insert_with(|| io_error(&dir, error));
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// The records and snapshots of the manifest that are still as Stash
/// wrote them, under one of `roots`. Each other file of the mount is
/// removed, and each file that someone else changed leaves the manifest.
fn restore(dir: &MountDir, roots: &[MountRoot]) -> Result<Restored, String> {
    let root = &dir.root;
    let mut manifest = load(&dir.manifest)?;
    let manifest_words = std::mem::take(&mut manifest.words);
    let mut restored = Restored::default();
    let mut gone = Vec::new();
    let mut first_error = None;
    for (rel, entry) in &mut manifest.files {
        let Holder::Mount { digest, len, mtime } = holder(root, rel, entry)? else {
            gone.push(rel.clone());
            continue;
        };
        let path = StashFilePath::parse(rel).ok().filter(|path| {
            roots
                .iter()
                .any(|root| root.strip_dir(path.parent()).is_some())
        });
        match (path, &entry.kind) {
            (Some(path), Kind::Record { .. } | Kind::Snapshot) => {
                entry.sha256 = vec![hex(&digest)];
                restored.files.push(RestoredFile {
                    path,
                    kind: entry.kind.clone(),
                    digest,
                    len,
                    mtime,
                    written_at: UNIX_EPOCH + Duration::from_secs(entry.written_at),
                    words: words_of(&manifest_words, entry),
                });
            }
            _ => match remove_file(root, rel) {
                Ok(()) => gone.push(rel.clone()),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            },
        }
    }
    // The temporary file of a first write that a crash stopped is beside a
    // file that is gone, so it goes before the manifest forgets that file.
    remove_temps(root, &manifest.files)?;
    for rel in gone {
        manifest.files.remove(&rel);
    }
    manifest.words = manifest_words;
    compact_words(&mut manifest);
    let dirs = manifest.dirs.clone();
    remove_dirs(root, &dirs, &mut manifest.dirs)?;
    save(&dir.manifest, &manifest)?;
    first_error.map_or(Ok(restored), Err)
}

/// Who holds `rel` under `root`. A path that the manifest does not list is
/// someone else's when anything is at it, or when a symbolic link is in it.
fn holder_of(root: &Path, rel: &str, manifest: &Manifest) -> Result<Holder, String> {
    match manifest.files.get(rel) {
        Some(entry) => holder(root, rel, entry),
        None if below(root, rel).is_err() || exists(&root.join(rel)) => Ok(Holder::Someone),
        None => Ok(Holder::Nobody),
    }
}

/// Who holds `rel` under `root`, whose manifest entry is `entry`. Only a
/// regular file whose digest the entry lists, on a path with no symbolic
/// link, is Stash's. A file that it may not read is someone else's. Any other
/// error is an error, not an answer, so that a passing fault does not take a
/// file away from the mount.
fn holder(root: &Path, rel: &str, entry: &Entry) -> Result<Holder, String> {
    let Ok(path) = below(root, rel) else {
        return Ok(Holder::Someone);
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Holder::Nobody),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(Holder::Someone);
        }
        Err(error) => return Err(io_error(&path, error)),
    };
    if !meta.is_file() {
        return Ok(Holder::Someone);
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(Holder::Someone);
        }
        Err(error) => return Err(io_error(&path, error)),
    };
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    Ok(if entry.sha256.contains(&hex(&digest)) {
        Holder::Mount {
            digest,
            len: bytes.len(),
            mtime: meta.modified().unwrap_or(UNIX_EPOCH),
        }
    } else {
        Holder::Someone
    })
}

/// The mount that the marker in `root` names, or `None` when there is no
/// marker, also when `root` is a file.
fn marked_owner(root: &Path) -> Result<Option<String>, String> {
    let marker = root.join(OWNER_MARKER);
    match fs::read_to_string(&marker) {
        Ok(owner) => Ok(Some(owner.trim().to_owned())),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(_) if marker.is_dir() => Err(format!(
            "{} is a directory, not a Stash owner marker; choose another mount_point",
            marker.display()
        )),
        Err(error) => Err(io_error(&marker, error)),
    }
}

/// Whether `root` is empty or does not exist.
fn is_empty(root: &Path) -> Result<bool, String> {
    match fs::read_dir(root) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(io_error(root, error)),
    }
}

/// The manifest at `path`, or an empty one when there is none. A path that
/// leaves the root is an error, so that no cleanup touches a file outside the
/// mount.
// shortcut: each write reads and saves the whole manifest; keep it in memory
// next to the `Index` if a large mount makes writes slow.
fn load(path: &Path) -> Result<Manifest, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Manifest::default()),
        Err(error) => return Err(io_error(path, error)),
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} does not parse: {error}", path.display()))?;
    let outside = manifest
        .files
        .keys()
        .chain(&manifest.dirs)
        .find(|rel| !is_relative(rel));
    if let Some(rel) = outside {
        return Err(format!(
            "{} lists {rel:?}, which is not a path in the mount",
            path.display()
        ));
    }
    Ok(manifest)
}

fn save(path: &Path, manifest: &Manifest) -> Result<(), String> {
    let bytes = serde_json::to_vec(manifest)
        .map_err(|error| format!("could not encode {}: {error}", path.display()))?;
    stash_persistence::write_atomic_in_existing_dir(path, &bytes)
        .map_err(|error| io_error(path, error))
}

/// Make `words` the keywords of the entry at `rel`, when it has one.
fn set_words(manifest: &mut Manifest, rel: &str, words: &Words) {
    let Some(entry) = manifest.files.get_mut(rel) else {
        return;
    };
    let table = &mut manifest.words;
    entry.words = words
        .iter()
        .filter_map(|word| {
            let place = match table.iter().position(|known| **known == **word) {
                Some(place) => place,
                None => {
                    table.push(word.to_string());
                    table.len() - 1
                }
            };
            u32::try_from(place).ok()
        })
        .collect();
}

/// Keep in [`Manifest::words`] only the words that an entry holds.
fn compact_words(manifest: &mut Manifest) {
    let old = std::mem::take(&mut manifest.words);
    let table = &mut manifest.words;
    let mut places: BTreeMap<u32, u32> = BTreeMap::new();
    for entry in manifest.files.values_mut() {
        entry.words = entry
            .words
            .iter()
            .filter_map(|place| {
                if let Some(new) = places.get(place) {
                    return Some(*new);
                }
                let word = old.get(*place as usize)?;
                let new = u32::try_from(table.len()).ok()?;
                table.push(word.clone());
                places.insert(*place, new);
                Some(new)
            })
            .collect();
    }
}

/// The keywords of `entry`, from the word list of its manifest. A place that
/// the list does not have is left out.
fn words_of(words: &[String], entry: &Entry) -> Words {
    entry
        .words
        .iter()
        .filter_map(|place| words.get(*place as usize))
        .map(|word| std::sync::Arc::from(word.as_str()))
        .collect()
}

/// Whether `rel` names a path below the root, and only below it.
fn is_relative(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Write the bytes of `write` at `rel` below `root`, read-only.
fn write_file(root: &Path, rel: &str, write: &Write) -> Result<(), String> {
    let target = below(root, rel)?;
    // The mtime is the time of the write, so `ls -t` sorts by when Stash
    // wrote each file.
    let options = WriteOptions {
        mode: FILE_MODE,
        mtime: Some(write.mtime),
    };
    stash_persistence::write_atomic_with(&target, &write.bytes, options)
        .map_err(|error| io_error(&target, error))
}

/// Remove the file at `rel` below `root`. A file that is already gone is
/// removed.
fn remove_file(root: &Path, rel: &str) -> Result<(), String> {
    let path = below(root, rel)?;
    match fs::remove_file(&path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(io_error(&path, error)),
        _ => Ok(()),
    }
}

/// The path of `rel` below `root`, or an error when a part of it is a
/// symbolic link, so that what Stash makes, changes, or removes there stays
/// below the root.
// shortcut: a link that someone makes after this check and before the call
// is followed; open each part with `O_NOFOLLOW` if that race must be closed.
fn below(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    for part in Path::new(rel).components() {
        path.push(part);
        if path.is_symlink() {
            return Err(format!(
                "{} is a symbolic link, and Stash makes, changes, or removes nothing \
                 through one",
                path.display()
            ));
        }
    }
    Ok(path)
}

/// Remove each temporary file that a write of a file of `files` left beside
/// it. A folder that a symbolic link reaches is not read.
fn remove_temps(root: &Path, files: &BTreeMap<String, Entry>) -> Result<(), String> {
    let folders: BTreeSet<&str> = files
        .keys()
        .map(|rel| rel.rsplit_once('/').map_or("", |(folder, _)| folder))
        .collect();
    for folder in folders {
        let Ok(dir) = below(root, folder) else {
            continue;
        };
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => return Err(io_error(&dir, error)),
        };
        let in_folder = |name: &str| match folder {
            "" => name.to_owned(),
            folder => format!("{folder}/{name}"),
        };
        for entry in entries {
            let entry = entry.map_err(|error| io_error(&dir, error))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let of_the_manifest = stash_persistence::temp_sibling_target(name)
                .is_some_and(|target| files.contains_key(&in_folder(target)));
            if of_the_manifest && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                remove_file(root, &in_folder(name))?;
            }
        }
    }
    Ok(())
}

/// Remove each directory of `rels` under `root` that is empty, deepest first,
/// and take each one that is gone out of `dirs`. A path that is no longer a
/// directory, or that a symbolic link reaches, leaves `dirs` and stays.
fn remove_dirs(
    root: &Path,
    rels: &BTreeSet<String>,
    dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    let mut first_error = None;
    // A child sorts after its parent, so the reverse order removes each
    // child before the directory that it keeps from being empty.
    for rel in rels.iter().rev() {
        let path = below(root, rel)
            .ok()
            .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()));
        let Some(path) = path else {
            dirs.remove(rel);
            continue;
        };
        match fs::remove_dir(&path) {
            Ok(()) => {
                dirs.remove(rel);
            }
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => {
                first_error.get_or_insert_with(|| io_error(&path, error));
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn io_error(path: &Path, source: io::Error) -> String {
    format!("i/o error on {}: {source}", path.display())
}

#[cfg(test)]
#[path = "tests/disk.rs"]
mod tests;
