//! The directories of the index: how many files each one holds, which ones
//! stay when they are empty, and which paths a new file can take. Only this
//! file writes `Index::dirs` and `Index::folded`.

use stash_path::{StashDirPath, StashFilePath};

use super::{Change, Index, ancestors};

/// One directory other than the root.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DirState {
    /// How many files are beneath it, at any depth.
    files: usize,
    /// Whether it stays when it is empty: a source root, a planned directory,
    /// or a directory of a virtual file, and each of their ancestors.
    keep: bool,
}

impl Index {
    /// Keep `dir` and its ancestors when they are empty.
    pub(crate) fn preserve(&mut self, change: &mut Change, dir: StashDirPath) {
        self.keep(&dir);
        if !dir.is_root() {
            change.dir(dir);
        }
    }

    /// Keep `dir` and its ancestors, with no disk work: a virtual file's
    /// directories are made when the file is written.
    pub(super) fn keep(&mut self, dir: &StashDirPath) {
        for dir in ancestors(dir) {
            self.dirs.entry(dir).or_default().keep = true;
        }
    }

    /// Whether a new file can take `path`: no file holds it, also with other
    /// case, no directory has its name, and no file has the name of one of its
    /// directories.
    pub(super) fn is_free(&self, path: &StashFilePath) -> bool {
        let as_dir = path.parent().join(path.file_name().as_name().clone());
        !self.folded.contains(&path.to_string().to_lowercase())
            && !self.dirs.contains_key(&as_dir)
            && ancestors(path.parent())
                .all(|dir| !self.folded.contains(&dir.to_string().to_lowercase()))
    }

    pub(super) fn count_in(&mut self, path: &StashFilePath) {
        self.folded.insert(path.to_string().to_lowercase());
        for dir in ancestors(path.parent()) {
            self.dirs.entry(dir).or_default().files += 1;
        }
    }

    /// Returns the directories that this leaves empty and that do not stay,
    /// deepest first.
    pub(super) fn count_out(&mut self, path: &StashFilePath) -> Vec<StashDirPath> {
        self.folded.remove(&path.to_string().to_lowercase());
        let mut emptied = Vec::new();
        for dir in ancestors(path.parent()).rev() {
            let Some(state) = self.dirs.get_mut(&dir) else {
                continue;
            };
            state.files = state.files.saturating_sub(1);
            if state.files == 0 && !state.keep {
                self.dirs.remove(&dir);
                emptied.push(dir);
            }
        }
        emptied
    }
}
