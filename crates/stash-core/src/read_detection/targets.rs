//! From the paths that a tool call read to the files of the mount.

use std::collections::HashSet;
use std::path::Path;

use stash_path::StashFilePath;

use super::{PathRead, glob};
use crate::index::Index;
use crate::paths;

/// A file of the mount that a tool call read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRead {
    pub file: StashFilePath,
    pub strategy: &'static str,
}

/// What one tool call read in the mount, as far as the disk tells.
#[derive(Debug)]
pub struct Targets(Vec<(Target, &'static str)>);

#[derive(Debug)]
enum Target {
    File(StashFilePath),
    /// The files below `folder` (empty for the mount root) whose paths below
    /// it match `pattern`.
    Glob {
        folder: String,
        pattern: String,
    },
}

impl Targets {
    /// `reads` below `root`, a canonical mount point.
    pub(crate) fn resolve(root: &Path, reads: Vec<PathRead>) -> Targets {
        let targets = reads
            .into_iter()
            .filter_map(|read| {
                let target = if let Some(pattern) = read.glob {
                    let folder = mount_path(root, &read.path)?;
                    Target::Glob { folder, pattern }
                } else {
                    Target::File(StashFilePath::parse(&mount_path(root, &read.path)?).ok()?)
                };
                Some((target, read.strategy))
            })
            .collect();
        Targets(targets)
    }

    /// Each file of `index` that the targets name, once, with the strategy
    /// that found it first.
    pub fn files(self, index: &Index) -> Vec<FileRead> {
        let mut out: Vec<FileRead> = Vec::new();
        let mut seen = HashSet::new();
        for (target, strategy) in self.0 {
            let files = match target {
                Target::File(file) => index.holds(&file).then_some(file).into_iter().collect(),
                Target::Glob { folder, pattern } => matching(index, &folder, &pattern),
            };
            for file in files {
                if seen.insert(file.clone()) {
                    out.push(FileRead { file, strategy });
                }
            }
        }
        out
    }
}

fn mount_path(root: &Path, path: &Path) -> Option<String> {
    let path = paths::canonical(path).ok()?;
    Some(path.strip_prefix(root).ok()?.to_str()?.to_owned())
}

fn matching(index: &Index, folder: &str, pattern: &str) -> Vec<StashFilePath> {
    let mut files: Vec<StashFilePath> = index
        .file_paths()
        .filter(|file| {
            let path = file.to_string();
            let below = if folder.is_empty() {
                Some(path.as_str())
            } else {
                path.strip_prefix(folder)
                    .and_then(|rest| rest.strip_prefix('/'))
            };
            below.is_some_and(|below| glob::matches(pattern, below))
        })
        .cloned()
        .collect();
    files.sort_unstable();
    files
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::testing::index_of;

    fn scratch(label: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("stash-targets-{label}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = paths::canonical(&dir).unwrap();
        (dir, root)
    }

    fn read(path: impl Into<PathBuf>, glob: Option<&str>, strategy: &'static str) -> PathRead {
        PathRead {
            path: path.into(),
            glob: glob.map(str::to_owned),
            strategy,
        }
    }

    fn files(root: &Path, index: &Index, reads: Vec<PathRead>) -> Vec<(String, &'static str)> {
        Targets::resolve(root, reads)
            .files(index)
            .into_iter()
            .map(|read| (read.file.to_string(), read.strategy))
            .collect()
    }

    #[test]
    fn a_path_counts_once_and_only_for_a_file_that_the_mount_holds() {
        let (dir, root) = scratch("paths");
        let index = index_of(&["sub/a.md"]);
        let reads = vec![
            read(dir.join("sub/./../sub/a.md"), None, "first"),
            read(root.join("sub/a.md"), None, "second"),
            read(dir.join("sub"), None, "first"),
            read(dir.join("sub/b.md"), None, "first"),
            read("/etc/hosts", None, "first"),
        ];

        let got = files(&root, &index, reads);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(
            got,
            [("sub/a.md".to_owned(), "first")],
            "the first spelling wins, and a folder, a missing file, and an outside file are not reads"
        );
    }

    #[test]
    fn a_glob_reads_each_file_of_the_index_that_it_matches_as_a_shell_would() {
        let (dir, root) = scratch("globs");
        let index = index_of(&[
            "sub/f.md",
            "sub/b.md",
            "sub/e.md",
            "sub/a.md",
            "sub/d.md",
            "sub/c.md",
            "sub/.h.md",
            "sub/x/c.md",
            "top.md",
        ]);
        let reads = vec![
            read(dir.join("sub"), Some("*.md"), "first"),
            read(&dir, Some("*/x/?.md"), "first"),
            read(dir.join("sub"), Some("*.txt"), "first"),
            read(dir.join("sub/a.md"), None, "second"),
        ];

        let got: Vec<String> = files(&root, &index, reads)
            .into_iter()
            .map(|(file, _)| file)
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(
            got,
            [
                "sub/a.md",
                "sub/b.md",
                "sub/c.md",
                "sub/d.md",
                "sub/e.md",
                "sub/f.md",
                "sub/x/c.md"
            ],
            "* does not cross a /, a dot file needs a dot, and a match is read once"
        );
    }
}
