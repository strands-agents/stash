//! The keywords of each record: the words of the searches that placed it, so
//! that the `SessionStart` digest can say what the files of the mount are
//! about now. A file keeps at most [`MAX_FILE_WORDS`], newest first.

use std::sync::Arc;

use stash_path::StashFilePath;

use super::{Change, Index};

/// The keywords of one file, newest first.
pub type Words = Arc<[Arc<str>]>;

/// The most keywords that one file keeps. A file that many searches hit keeps
/// the words of the latest ones.
pub(crate) const MAX_FILE_WORDS: usize = 12;

/// A record of the mount, in the order of its last use.
#[derive(Debug)]
pub struct RecentFile<'a> {
    pub path: &'a StashFilePath,
    /// The index of the source that holds it.
    pub source: usize,
    pub words: &'a [Arc<str>],
}

/// `new` first, then the words of `old` that `new` does not hold, up to
/// [`MAX_FILE_WORDS`].
pub(crate) fn merged(new: &Words, old: &Words) -> Words {
    new.iter()
        .chain(old.iter().filter(|word| !new.contains(word)))
        .take(MAX_FILE_WORDS)
        .cloned()
        .collect()
}

impl Index {
    /// Put `words` first in the keywords of the file at `path`, and keep the
    /// older ones after them up to [`MAX_FILE_WORDS`]. The change carries the
    /// new keywords to the manifest, so that a restart keeps them.
    pub(crate) fn add_words(&mut self, change: &mut Change, path: &StashFilePath, words: &Words) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        let merged = merged(words, &file.words);
        if merged != file.words {
            file.words = merged.clone();
            change.words(path.clone(), merged);
        }
    }

    /// The records, used last first, with their keywords. A record is used
    /// when it is placed and when the agent reads it.
    pub fn recent(&self) -> impl Iterator<Item = RecentFile<'_>> {
        self.eviction.iter().rev().filter_map(|(_, path)| {
            let file = self.files.get(path)?;
            Some(RecentFile {
                path,
                source: file.origin.source()?,
                words: &file.words,
            })
        })
    }
}
