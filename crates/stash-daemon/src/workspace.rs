//! A workspace read as a hydration input: the text files in its root are what
//! the customer wrote about the project they are about to ask questions in, so
//! they are the closest thing to a first prompt available before one arrives.
//!
//! [`queries_from`] turns that directory into search queries. One query per
//! file, the file's own text truncated — not sentences extracted from it, and
//! not the filename alone. There is no model in the daemon to summarize with,
//! and a heading-by-heading split multiplies every file by the number of
//! sections and then again by the number of scopes it is searched in, which is
//! the latency budget of a whole mount spent on one directory listing.
//!
//! Two things are deliberately left out. A file holding [`STEERING_BEGIN`] is
//! skipped entirely: that text is ours, written by `attach`, and searching
//! memory for our own instructions retrieves nothing about the customer while
//! costing a call. So are the harness steering files by name, which is where
//! that block normally lands. Nothing recurses — a workspace root is a
//! description of a project, while its subtrees are the project itself, and
//! walking them would turn every vendored `README.md` into a query.

use std::path::{Path, PathBuf};

/// Marks the start of the block `attach` owns in a steering file.
///
/// Defined here rather than next to the code that writes it because the reader
/// and the writer have to agree: a marker spelled two ways would let the daemon
/// feed `attach`'s own steering text back to the backend as a question.
pub const STEERING_BEGIN: &str = "<!-- BEGIN strands-stash -->";
/// Marks the end of the block `attach` owns in a steering file.
pub const STEERING_END: &str = "<!-- END strands-stash -->";

/// How many of a workspace's files become queries.
///
/// Fixed for the same reason the profile queries are: each one is a backend call
/// per scope, so this is latency to spend rather than a number to let a
/// directory grow without bound. Which files win is decided by [`ranked`], not
/// by whatever order the filesystem happens to return.
const MAX_FILES: usize = 6;

/// Longest query text taken from one file, in characters.
const MAX_QUERY_CHARS: usize = 2_000;

/// Most bytes read from a candidate file. Well above [`MAX_QUERY_CHARS`] worth
/// of UTF-8, and low enough that a stray multi-gigabyte log named `notes.txt`
/// cannot be slurped into memory.
const MAX_FILE_BYTES: usize = 64 * 1024;

/// The extensions a workspace file needs to be treated as prose.
const PROSE_EXTENSIONS: [&str; 4] = ["md", "markdown", "txt", "text"];

/// Steering files a harness owns, which `attach` writes its block into. Skipped
/// by name as well as by marker, so a file whose block a customer deleted by
/// hand does not come back as a query full of harness instructions.
const HARNESS_STEERING: [&str; 3] = ["CLAUDE.md", "AGENTS.md", "GEMINI.md"];

/// One query derived from one workspace file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceQuery {
    /// The file it came from, for logs: a query nobody can trace back to a file
    /// is one nobody can explain.
    pub file: PathBuf,
    /// What to ask the backend.
    pub text: String,
}

/// The queries `root`'s own text files ask, best first, at most [`MAX_FILES`].
///
/// A root that cannot be read yields nothing. Hydrating from a workspace is an
/// improvement on the first turn, never a precondition for serving one, so
/// every failure here is logged and skipped rather than propagated.
pub fn queries_from(root: &Path) -> Vec<WorkspaceQuery> {
    let mut queries = Vec::new();
    for file in ranked(root) {
        if queries.len() == MAX_FILES {
            tracing::debug!(
                "workspace hydration: taking only {MAX_FILES} files from {}; {} was not read",
                root.display(),
                file.display()
            );
            break;
        }
        if let Some(text) = query_text(&file) {
            queries.push(WorkspaceQuery { file, text });
        }
    }
    queries
}

/// The candidate files in `root`, in the order they should be spent.
///
/// `README` first because it is the one file written to be read first, then
/// alphabetically — a deterministic order, so a workspace over the budget
/// always loses the same files rather than whichever ones `read_dir` returned
/// last.
fn ranked(root: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                "workspace hydration: cannot read {}: {error}",
                root.display()
            );
            return Vec::new();
        }
    };

    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // Dotfiles are configuration and caches, not a description of the
            // project. `.claude/` and friends live here too.
            if name.starts_with('.') || HARNESS_STEERING.contains(&name.as_str()) {
                return None;
            }
            let path = entry.path();
            let extension = path.extension()?.to_string_lossy().to_lowercase();
            if !PROSE_EXTENSIONS.contains(&extension.as_str()) {
                return None;
            }
            // `metadata` follows symlinks: a link to a file is a file. Nothing
            // recurses, so a link to a directory is simply not one of these.
            entry.metadata().ok()?.is_file().then_some(path)
        })
        .collect();

    files.sort_by_key(|path| {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let readme = !name.starts_with("readme");
        (readme, name)
    });
    files
}

/// `file`'s text as a query, or `None` if there is nothing worth asking.
fn query_text(file: &Path) -> Option<String> {
    let bytes = read_capped(file)?;
    let text = String::from_utf8_lossy(&bytes);
    if text.contains(STEERING_BEGIN) {
        tracing::debug!(
            "workspace hydration: skipping {}; it holds the generated steering block",
            file.display()
        );
        return None;
    }
    // Truncated by characters, not bytes: a cut inside a codepoint would send a
    // replacement character to the backend as part of the question.
    let query: String = text.trim().chars().take(MAX_QUERY_CHARS).collect();
    let query = query.trim_end().to_string();
    if query.is_empty() {
        return None;
    }
    Some(query)
}

/// At most [`MAX_FILE_BYTES`] from `file`, or `None` if it cannot be read.
fn read_capped(file: &Path) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut buffer = Vec::new();
    match std::fs::File::open(file)
        .and_then(|handle| handle.take(MAX_FILE_BYTES as u64).read_to_end(&mut buffer))
    {
        Ok(_) => Some(buffer),
        Err(error) => {
            tracing::debug!(
                "workspace hydration: cannot read {}: {error}",
                file.display()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch workspace holding `files`, as (relative path, contents).
    fn workspace(files: &[(&str, &str)]) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "stash-workspace-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for (name, contents) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("scratch dir");
            std::fs::write(&path, contents).expect("scratch file");
        }
        std::fs::create_dir_all(&root).expect("scratch root");
        root
    }

    fn texts(root: &Path) -> Vec<String> {
        queries_from(root)
            .into_iter()
            .map(|query| query.text)
            .collect()
    }

    #[test]
    fn only_prose_in_the_root_becomes_a_query() {
        let root = workspace(&[
            ("README.md", "a memory filesystem"),
            ("notes.txt", "what is left to do"),
            ("Cargo.toml", "[package]"),
            ("logo.png", "PNG bytes"),
            (".hidden.md", "private"),
            ("crates/inner/README.md", "a vendored readme"),
        ]);

        assert_eq!(
            texts(&root),
            ["a memory filesystem", "what is left to do"],
            "no config, no binaries, no dotfiles, and nothing below the root"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_readme_is_asked_first() {
        // Whatever the budget, the file written to be read first is the one that
        // survives it.
        let root = workspace(&[
            ("architecture.md", "how it fits together"),
            ("README.md", "what it is"),
            ("zzz.txt", "trailing"),
        ]);

        assert_eq!(
            texts(&root),
            ["what it is", "how it fits together", "trailing"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_file_holding_our_own_steering_block_is_not_a_question() {
        // The failure this guards: `attach` writes the block, then hydration
        // reads it back and asks memory about Stash's own instructions.
        let root = workspace(&[(
            "onboarding.md",
            &format!("welcome\n\n{STEERING_BEGIN}\nrun stash search\n{STEERING_END}\n"),
        )]);

        assert!(texts(&root).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn harness_steering_files_are_skipped_by_name() {
        // Even with the block removed by hand, what is left is instructions to a
        // harness, not a description of the customer's project.
        let root = workspace(&[
            ("CLAUDE.md", "always run the tests"),
            ("AGENTS.md", "prefer small commits"),
            ("README.md", "the project"),
        ]);

        assert_eq!(texts(&root), ["the project"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn no_more_than_the_file_budget_is_asked() {
        let files: Vec<(String, String)> = (0..MAX_FILES + 4)
            .map(|i| (format!("doc-{i:02}.md"), format!("section {i}")))
            .collect();
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(name, body)| (name.as_str(), body.as_str()))
            .collect();
        let root = workspace(&borrowed);

        let queries = queries_from(&root);
        assert_eq!(queries.len(), MAX_FILES);
        assert!(
            queries[0].file.ends_with("doc-00.md"),
            "the budget is spent in order, not at random: {:?}",
            queries[0].file
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_long_file_is_truncated_on_a_character_boundary() {
        // A multi-byte character straddling the cut must not reach the backend
        // as a replacement character.
        let body = "é".repeat(MAX_QUERY_CHARS * 2);
        let root = workspace(&[("README.md", &body)]);

        let queries = queries_from(&root);
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].text.chars().count(), MAX_QUERY_CHARS);
        assert!(!queries[0].text.contains('\u{fffd}'), "no lossy cut");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_file_asks_nothing() {
        let root = workspace(&[("README.md", "   \n\n\t"), ("notes.txt", "real content")]);

        assert_eq!(texts(&root), ["real content"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_workspace_yields_no_queries_rather_than_failing() {
        // Hydrating from a workspace improves a first turn; it never gates one.
        assert!(queries_from(Path::new("/nonexistent/stash/workspace")).is_empty());
    }
}
