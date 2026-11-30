//! Finds the files of a mount that the tool calls of an agent read. The
//! strategies run surest first, and one can stop the rest. A read is found in
//! two steps: [`ReadDetector::targets`] reads the disk, so it runs outside the
//! lock of the index, and [`Targets::files`] reads the index.

mod glob;
mod strategy;
mod targets;
mod tool_input_strategy;

use std::path::{Path, PathBuf};

use stash_backend::ToolUse;

pub use strategy::{DetectionStrategy, Found};
pub use targets::{FileRead, Targets};
pub use tool_input_strategy::ToolInputStrategy;

/// A path as the tool call names it: absolute, but not canonical.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathRead {
    pub path: PathBuf,
    /// A glob of the paths below `path`, which is then a folder.
    pub glob: Option<String>,
    pub strategy: &'static str,
}

pub struct ReadDetector {
    /// The mount point, with its symlinks resolved.
    root: PathBuf,
    strategies: Vec<Box<dyn DetectionStrategy>>,
}

impl ReadDetector {
    pub fn new(mount_point: &Path, strategies: Vec<Box<dyn DetectionStrategy>>) -> Self {
        let root = crate::paths::canonical(mount_point).unwrap_or_else(|_| mount_point.into());
        ReadDetector { root, strategies }
    }

    pub fn with_every_strategy(mount_point: &Path) -> Self {
        ReadDetector::new(mount_point, vec![Box::new(ToolInputStrategy)])
    }

    /// What `used` read in the mount, as far as the disk tells. It makes
    /// blocking calls.
    pub fn targets(&self, used: &ToolUse) -> Targets {
        Targets::resolve(&self.root, self.reads(used))
    }

    /// One path can come more than once.
    fn reads(&self, used: &ToolUse) -> Vec<PathRead> {
        let mut reads = Vec::new();
        for strategy in &self.strategies {
            let found = strategy.find(used);
            let paths = found.paths.into_iter().map(|path| (path, None));
            let globs = found
                .globs
                .into_iter()
                .map(|(folder, pattern)| (folder, Some(pattern)));
            reads.extend(paths.chain(globs).map(|(path, glob)| PathRead {
                path,
                glob,
                strategy: strategy.name(),
            }));
            if found.complete {
                break;
            }
        }
        reads
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Finds {
        name: &'static str,
        paths: &'static [&'static str],
        complete: bool,
    }

    impl DetectionStrategy for Finds {
        fn name(&self) -> &'static str {
            self.name
        }

        fn find(&self, _: &ToolUse) -> Found {
            Found {
                paths: self.paths.iter().map(PathBuf::from).collect(),
                complete: self.complete,
                ..Found::default()
            }
        }
    }

    fn finds(
        name: &'static str,
        paths: &'static [&'static str],
        complete: bool,
    ) -> Box<dyn DetectionStrategy> {
        Box::new(Finds {
            name,
            paths,
            complete,
        })
    }

    fn reads(detector: &ReadDetector) -> Vec<(String, &'static str)> {
        let used = ToolUse {
            name: "Bash".into(),
            input: serde_json::json!({ "command": "x" }),
            output: None,
            cwd: None,
        };
        detector
            .reads(&used)
            .into_iter()
            .map(|read| (read.path.display().to_string(), read.strategy))
            .collect()
    }

    #[test]
    fn each_strategy_runs_in_order_until_one_explains_the_whole_call() {
        let detector = ReadDetector::new(
            Path::new("/m"),
            vec![
                finds("first", &["/m/a.md"], false),
                finds("second", &["/m/b.md"], true),
                finds("third", &["/m/c.md"], false),
            ],
        );

        assert_eq!(
            reads(&detector),
            [
                ("/m/a.md".to_owned(), "first"),
                ("/m/b.md".to_owned(), "second")
            ]
        );
    }
}
