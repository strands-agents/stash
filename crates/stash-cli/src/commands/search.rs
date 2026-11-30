//! `stash search` — a one-shot semantic search an agent invokes.
//!
//! ```text
//! stash search team-memory "how does idempotency work" \
//!     --path /agentcore-memory/team-memory/actor/alice/*
//! stash search team-memory "deploy strategy" \
//!     --path /agentcore-memory/team-memory/* --top-k 5 --json
//! ```

use std::num::NonZeroUsize;
use std::time::Duration;

use serde::Serialize;
use stash_persistence::{DailyLog, DailyLogDiagnostic};

use crate::SearchArgs;
use crate::output::{out, outln};
use stash_backend::shown::{self, ShownPreview};
use stash_daemon::control::{Hit, SearchResult};
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError};
use stash_sync::Harness;

const JSON_VERSION: u32 = 1;
/// The wait for the daemon for each `--path`, because the daemon searches
/// them one after another. An aws-context search waits up to 120 s for its
/// answer, after up to 60 s for the handshake of a new session.
const PATH_WAIT: Duration = Duration::from_secs(180);

const OVERFLOW_MARKER: &str = "[preview omitted, listing budget reached]";
/// A group prints its shared folder once only when that makes the group at
/// least this much shorter. Below it, the `folder:` line and the footer
/// sentence cost about what the shorter paths save.
const MIN_SAVED_CHARS: usize = 100;
/// The start of a hit's line when it shows its full path.
const FULL_PATH: &str = "  ";
/// The start of a hit's line when it shows its path below a `folder:` line.
const RELATIVE_PATH: &str = "  - ";
const FOLDER_LINE: &str = "  folder: ";

pub fn run(args: SearchArgs, home: &StashHome) -> i32 {
    let results = match results_of(&args, home) {
        Ok(results) => results,
        Err(error) => {
            tracing::error!("{error}");
            return 1;
        }
    };

    // Diagnostics went to the logger (stderr); results are data, so they go to
    // stdout for the user to read or pipe.
    if args.json {
        match render_json(&args.query, &results) {
            Ok(json) => outln!("{json}"),
            Err(e) => {
                tracing::error!("failed to render results as JSON: {e}");
                return 1;
            }
        }
    } else {
        out!("{}", render_text(&results));
    }
    0
}

/// The results of the search that `args` asks for, after it is logged in the
/// mount's search log. `stash search` prints them, and the `search` tool of
/// `stash mcp` answers with them.
pub(crate) fn results_of(args: &SearchArgs, home: &StashHome) -> Result<Vec<SearchResult>, String> {
    let top_k = usize::try_from(args.top_k)
        .ok()
        .and_then(NonZeroUsize::new)
        .ok_or_else(|| format!("--top-k must be at least 1, got {}", args.top_k))?;
    if args.path.is_empty() {
        return Err("at least one --path is required for search".into());
    }

    // The daemon leaves out the notes of this session, which the agent has.
    let session = Harness::agent_session().unwrap_or_else(|error| {
        tracing::warn!("the search leaves out no note: {error}");
        None
    });
    // `search` never spawns a daemon: it is served by an already-mounted
    // filesystem, so there is nothing to search (and no results to read) if the
    // daemon is not running.
    let paths = u32::try_from(args.path.len()).unwrap_or(u32::MAX);
    let results = ControlClient::new(home.control_socket())
        .with_request_timeout(PATH_WAIT.saturating_mul(paths))
        .search(
            args.name.clone(),
            args.query.clone(),
            args.path.clone(),
            top_k.get(),
            session,
        )
        .map_err(|error| match error {
            ControlError::NoDaemon(_) => format!(
                "no mount {:?} is being served: `stash search` reads an \
                 already-mounted filesystem, which this environment has not set up. \
                 Answer from what you already know; its operator mounts it out of band",
                args.name,
            ),
            other => other.to_string(),
        })?;
    log_invocation(args, &results, home);
    Ok(results)
}

/// Append a best-effort, one-line record of this invocation.
fn log_invocation(args: &SearchArgs, results: &[SearchResult], home: &StashHome) {
    let directory = home.mount_search_log_dir(&args.name);
    let total: usize = results.iter().map(|result| result.hits.len()).sum();
    let paths = args.path.join(" ");
    let line = format!(
        "pid={} served_by=daemon paths={paths:?} top_k={} hits={total} query={:?}\n",
        std::process::id(),
        args.top_k,
        args.query,
    );
    match DailyLog::open(&directory) {
        Ok(file) => {
            if let Err(error) = file.append(line.as_bytes()) {
                tracing::warn!(
                    "the search log of mount {:?} could not be written in {}: {error}",
                    args.name,
                    directory.display()
                );
            }
            match file.take_diagnostic() {
                Ok(Some(DailyLogDiagnostic::RetentionFailed(error))) => tracing::warn!(
                    "the search log of mount {:?} could not be pruned in {}: {error}",
                    args.name,
                    directory.display()
                ),
                Ok(Some(DailyLogDiagnostic::RetentionRecovered)) => tracing::info!(
                    "the search log retention of mount {:?} works again",
                    args.name
                ),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    "the search log retention of mount {:?} could not be inspected: {error}",
                    args.name
                ),
            }
        }
        Err(error) => {
            tracing::warn!(
                "the search log of mount {:?} could not be opened in {}: {error}",
                args.name,
                directory.display()
            );
        }
    }
}

fn budget_previews(results: &[SearchResult]) -> Vec<ShownPreview<'_>> {
    shown::budget_previews(
        results
            .iter()
            .flat_map(|result| &result.hits)
            .map(|hit| hit.preview.as_str()),
    )
}

/// The longest folder, with its `/`, that holds each of `paths`. `None` when
/// only the root holds them all. It compares text and resolves nothing, so the
/// folder and the rest of a path give that path back exactly. A path below the
/// mount point has no `.` or `..` names (`PathSegment`).
fn common_folder<'a>(paths: &[&'a str]) -> Option<&'a str> {
    let (first, rest) = paths.split_first()?;
    let mut folder = first.get(..=first.rfind('/')?)?;
    for path in rest {
        while !path.starts_with(folder) {
            let parent = folder.strip_suffix('/')?;
            folder = parent.get(..=parent.rfind('/')?)?;
        }
    }
    (folder != "/").then_some(folder)
}

/// One hit and what the listing shows of its preview.
type Shown<'a> = (&'a Hit, Option<ShownPreview<'a>>);

/// The hits of one group. With `folder`, the folder is printed once and each
/// path below it is relative to it. Each line of a preview is indented under
/// its path.
fn render_hits(group: &[Shown<'_>], folder: Option<&str>) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if let Some(folder) = folder {
        let _ = writeln!(out, "{FOLDER_LINE}{folder}");
    }
    for (hit, shown) in group {
        match folder.and_then(|folder| hit.path.strip_prefix(folder)) {
            Some(relative) => {
                let _ = writeln!(out, "{RELATIVE_PATH}{relative}");
            }
            None => {
                let _ = writeln!(out, "{FULL_PATH}{}", hit.path);
            }
        }
        match shown {
            Some(ShownPreview::Whole(text)) if !text.trim().is_empty() => {
                for line in text.lines() {
                    if line.is_empty() {
                        out.push('\n');
                    } else {
                        let _ = writeln!(out, "    {line}");
                    }
                }
                out.push('\n');
            }
            Some(ShownPreview::FirstLine(line)) => {
                let _ = writeln!(out, "    {line}  {OVERFLOW_MARKER}");
            }
            Some(ShownPreview::Whole(_)) | None => {}
        }
    }
    out
}

/// The folder that a group prints once: the folder of its hits, when that
/// saves at least [`MIN_SAVED_CHARS`]. The previews read the same in both
/// layouts, so only the path lines and the `folder:` line count.
fn shared_folder<'a>(group: &[Shown<'a>]) -> Option<&'a str> {
    let paths: Vec<&str> = group.iter().map(|(hit, _)| hit.path.as_str()).collect();
    let folder = common_folder(&paths)?;
    let length = folder.chars().count();
    let saved = group.len() * (length + FULL_PATH.len()).saturating_sub(RELATIVE_PATH.len());
    let cost = FOLDER_LINE.len() + length + 1;
    (saved >= cost + MIN_SAVED_CHARS).then_some(folder)
}

/// Results grouped by `--path`, with a banner for each group.
pub(crate) fn render_text(results: &[SearchResult]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mut any_folder = false;
    let mut shown = budget_previews(results).into_iter();
    for SearchResult {
        raw_path: raw,
        hits,
        note,
        ..
    } in results
    {
        // Each hit takes its preview here, before a note can skip the group,
        // so the previews of later groups stay with their own hits.
        let group: Vec<Shown<'_>> = hits.iter().map(|hit| (hit, shown.next())).collect();
        if let Some(note) = note {
            let _ = writeln!(out, "{raw} — {note}");
            continue;
        }
        let _ = writeln!(out, "{raw} — {} result(s):", hits.len());
        let folder = shared_folder(&group);
        any_folder |= folder.is_some();
        out.push_str(&render_hits(&group, folder));
    }

    let total: usize = results.iter().map(|r| r.hits.len()).sum();
    let searched = results.iter().any(|r| r.note.is_none());
    if total == 0 && searched {
        out.push_str("\nNo results.\n");
    } else if total > 0 {
        // The daemon seeded these records into the `Core` that serves the mount,
        // so the paths above resolve.
        out.push_str("\nEach search result above is a file path followed by its preview. ");
        if any_folder {
            out.push_str("A path after `- ` is relative to the `folder:` line above it. ");
        }
        out.push_str("Read the file if the preview is not sufficient.\n");
    }
    out
}

/// Borrowed JSON view of one invocation. Field declaration order is the emitted
/// key order.
#[derive(Serialize)]
struct JsonReport<'a> {
    version: u32,
    query: &'a str,
    results: Vec<JsonPathResult<'a>>,
}

#[derive(Serialize)]
struct JsonPathResult<'a> {
    path: &'a str,
    mount: &'a str,
    hits: Vec<JsonHit<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'a str>,
}

#[derive(Serialize)]
struct JsonHit<'a> {
    path: &'a str,
    preview: &'a str,
    score: Option<f64>,
    /// Present only when the listing budget cut this hit to its first line.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    preview_omitted: bool,
}

fn render_json(query: &str, results: &[SearchResult]) -> serde_json::Result<String> {
    let shown = budget_previews(results);
    let mut shown = shown.iter();
    let results = results
        .iter()
        .map(|r| JsonPathResult {
            path: &r.raw_path,
            mount: &r.mount,
            hits: r
                .hits
                .iter()
                .map(|hit| {
                    let shown = shown.next();
                    JsonHit {
                        path: &hit.path,
                        preview: shown.map_or(hit.preview.as_str(), ShownPreview::text),
                        score: hit.score,
                        preview_omitted: matches!(shown, Some(ShownPreview::FirstLine(_))),
                    }
                })
                .collect(),
            note: r.note.as_deref(),
        })
        .collect();
    serde_json::to_string_pretty(&JsonReport {
        version: JSON_VERSION,
        query,
        results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_backend::shown::{LISTING_BUDGET_CHARS, OVERFLOW_LINE_CHARS};
    use stash_daemon::control::Hit;

    fn result(raw: &str, hits: Vec<Hit>) -> SearchResult {
        SearchResult {
            raw_path: raw.to_string(),
            mount: "memory".to_string(),
            hits,
            note: None,
        }
    }

    fn hit(path: &str) -> Hit {
        Hit {
            path: path.to_string(),
            preview: "a preview".to_string(),
            score: Some(0.9),
        }
    }

    fn no_search(raw: &str) -> SearchResult {
        SearchResult {
            note: Some(
                "mcp/deepwiki has no search. Browse its files locally: ls, cat, or grep \
                 /tmp/m/mcp/deepwiki/"
                    .to_string(),
            ),
            ..result(raw, Vec::new())
        }
    }

    #[test]
    fn a_source_with_no_search_shows_its_note_and_no_result_count() {
        let alone = render_text(&[no_search("/mcp/deepwiki/*")]);
        assert_eq!(
            alone,
            "/mcp/deepwiki/* — mcp/deepwiki has no search. Browse its files locally: ls, \
             cat, or grep /tmp/m/mcp/deepwiki/\n",
            "a note is not a search that found nothing"
        );

        let mixed = render_text(&[no_search("/mcp/deepwiki/*"), result("/memory/*", vec![])]);
        assert!(mixed.contains("/memory/* — 0 result(s):"), "{mixed}");
        assert!(mixed.ends_with("\nNo results.\n"), "{mixed}");
    }

    #[test]
    fn json_has_the_note_of_a_source_with_no_search_and_only_then() {
        let json = render_json(
            "q",
            &[no_search("/mcp/deepwiki/*"), result("/memory/*", vec![])],
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            value["results"][0]["note"]
                .as_str()
                .unwrap()
                .starts_with("mcp/deepwiki has no search."),
            "{json}"
        );
        assert!(value["results"][1].get("note").is_none(), "{json}");
    }

    #[test]
    fn json_keeps_emitting_raw_paths_under_the_path_key() {
        // The `--json` contract predates the socket channel; renaming its keys
        // alongside the wire types would break every consumer.
        let json = render_json(
            "q",
            &[result("/memory/actor/alice/*", vec![hit("/mnt/x/a.md")])],
        )
        .expect("render");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["results"][0]["path"], "/memory/actor/alice/*");
        assert_eq!(parsed["results"][0]["hits"][0]["path"], "/mnt/x/a.md");
        assert_eq!(parsed["query"], "q");
    }

    #[test]
    fn json_has_no_cache_keys() {
        let json =
            render_json("q", &[result("/memory", vec![hit("/mnt/x/a.md")])]).expect("render");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["version"], 1);
        for key in ["cache_hit", "fuzzy_pct"] {
            assert!(parsed["results"][0].get(key).is_none(), "{key}: {json}");
        }
    }

    #[test]
    fn json_omits_the_inode_entirely() {
        // An ino is private to the daemon's tables; it must never reach a consumer.
        let json =
            render_json("q", &[result("/memory", vec![hit("/mnt/x/a.md")])]).expect("render");
        assert!(!json.contains("ino"), "{json}");
    }

    fn hit_with_preview(path: &str, preview: &str) -> Hit {
        Hit {
            path: path.to_string(),
            preview: preview.to_string(),
            score: None,
        }
    }

    #[test]
    fn text_indents_each_line_of_a_preview_under_its_path() {
        let text = render_text(&[result(
            "/memory/*",
            vec![
                hit_with_preview("/mnt/x/r.md", "# Title\n\n## Hints\n\nBuild first."),
                hit_with_preview("/mnt/x/e.md", "[SUCCESS] To migrate."),
                hit_with_preview("/mnt/x/f.md", ""),
                hit_with_preview("/mnt/x/g.md", "  \n "),
            ],
        )]);
        assert_eq!(
            text,
            "/memory/* — 4 result(s):\n\
             \x20 /mnt/x/r.md\n\
             \x20   # Title\n\
             \n\
             \x20   ## Hints\n\
             \n\
             \x20   Build first.\n\
             \n\
             \x20 /mnt/x/e.md\n\
             \x20   [SUCCESS] To migrate.\n\
             \n\
             \x20 /mnt/x/f.md\n\
             \x20 /mnt/x/g.md\n\
             \n\
             Each search result above is a file path followed by its preview. \
             Read the file if the preview is not sufficient.\n"
        );
        assert_eq!(
            render_text(&[result("/memory/*", vec![])]),
            "/memory/* — 0 result(s):\n\nNo results.\n"
        );
    }

    #[test]
    fn once_the_budget_is_spent_each_later_hit_shows_its_first_line_over_every_path() {
        let big = "b".repeat(LISTING_BUDGET_CHARS - 10);
        let long_line = "l".repeat(OVERFLOW_LINE_CHARS + 20);
        let text = render_text(&[
            result("/a/*", vec![hit_with_preview("/mnt/a/1.md", &big)]),
            result(
                "/b/*",
                vec![
                    hit_with_preview("/mnt/b/1.md", "\n  # Second\nmore"),
                    hit_with_preview("/mnt/b/2.md", "tiny"),
                    hit_with_preview("/mnt/b/3.md", &long_line),
                ],
            ),
        ]);
        assert!(
            text.contains(&format!("    {big}\n")),
            "the first preview is whole"
        );
        assert!(
            text.contains(&format!("    # Second  {OVERFLOW_MARKER}\n")),
            "{text}"
        );
        assert!(
            text.contains(&format!("    tiny  {OVERFLOW_MARKER}\n")),
            "a short hit after the budget is spent is cut too, so the order stays the rank"
        );
        assert!(text.contains(&format!(
            "    {}…  {OVERFLOW_MARKER}\n",
            "l".repeat(OVERFLOW_LINE_CHARS)
        )));
        assert!(!text.contains("more"), "{text}");
    }

    #[test]
    fn json_marks_only_the_hits_that_the_budget_cut() {
        let plain = render_json("q", &[result("/memory", vec![hit("/mnt/x/a.md")])]).unwrap();
        assert!(!plain.contains("preview_omitted"), "{plain}");

        let big = "b".repeat(LISTING_BUDGET_CHARS);
        let json = render_json(
            "q",
            &[result(
                "/memory",
                vec![
                    hit_with_preview("/mnt/x/a.md", &big),
                    hit_with_preview("/mnt/x/b.md", "# Second\nmore"),
                    hit_with_preview("/mnt/x/c.md", ""),
                    hit_with_preview("/mnt/x/d.md", "  \n "),
                ],
            )],
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let hits = &parsed["results"][0]["hits"];
        assert_eq!(hits[0].get("preview_omitted"), None);
        assert_eq!(hits[0]["preview"], big.as_str());
        assert_eq!(hits[1]["preview_omitted"], true);
        assert_eq!(hits[1]["preview"], "# Second");
        assert_eq!(
            hits[2].get("preview_omitted"),
            None,
            "an empty preview loses nothing"
        );
        assert_eq!(hits[3].get("preview_omitted"), None, "nor does a blank one");
    }

    fn hit_with(path: &str, preview: &str) -> Hit {
        Hit {
            preview: preview.to_string(),
            ..hit(path)
        }
    }

    /// A folder of `len` characters, with its `/`.
    fn folder_of(len: usize) -> String {
        format!("/{}/", "f".repeat(len - 2))
    }

    #[test]
    fn hits_in_one_long_folder_print_the_folder_once_and_each_path_below_it() {
        let notes =
            "/tmp/stash/insurance-agent/agentcore-memory/customer-memory/actor/agent/notes/";
        let text = render_text(&[
            result(
                "/agentcore-memory/customer-memory/actor/agent/*",
                vec![
                    hit_with(&format!("{notes}glossary/a.md"), "Glossary: red-file …"),
                    hit_with(&format!("{notes}payments/b.md"), "Payments: 137 rows"),
                    hit_with(&format!("{notes}payments/c.md"), "Payments: refunds"),
                ],
            ),
            result(
                "/mcp/redshift/*",
                vec![hit_with("/tmp/m/mcp/q.md", "| id |")],
            ),
        ]);
        assert_eq!(
            text,
            format!(
                "/agentcore-memory/customer-memory/actor/agent/* — 3 result(s):\n\
                 \x20 folder: {notes}\n\
                 \x20 - glossary/a.md\n\
                 \x20   Glossary: red-file …\n\
                 \n\
                 \x20 - payments/b.md\n\
                 \x20   Payments: 137 rows\n\
                 \n\
                 \x20 - payments/c.md\n\
                 \x20   Payments: refunds\n\
                 \n\
                 /mcp/redshift/* — 1 result(s):\n\
                 \x20 /tmp/m/mcp/q.md\n\
                 \x20   | id |\n\
                 \n\
                 \n\
                 Each search result above is a file path followed by its preview. \
                 A path after `- ` is relative to the `folder:` line above it. \
                 Read the file if the preview is not sufficient.\n"
            ),
            "a group of one hit keeps its full path"
        );
    }

    #[test]
    fn a_group_prints_its_folder_only_when_that_saves_the_minimum() {
        // Two hits save the folder less its `- ` on each path, and pay a
        // `  folder: ` line: 2 × (F − 2) − (F + 11) = F − 15 characters.
        let render = |folder: &str| {
            render_text(&[result(
                "/notes/*",
                vec![hit(&format!("{folder}a.md")), hit(&format!("{folder}b.md"))],
            )])
        };
        let enough = render(&folder_of(MIN_SAVED_CHARS + 15));
        assert!(enough.contains("\n  folder: "), "{enough}");
        assert!(
            enough.contains("relative to the `folder:` line"),
            "{enough}"
        );

        let short = folder_of(MIN_SAVED_CHARS + 14);
        let flat = render(&short);
        assert!(!flat.contains("folder: "), "{flat}");
        assert!(flat.contains(&format!("\n  {short}a.md\n")), "{flat}");
        assert!(
            !flat.contains("relative to"),
            "the footer explains a folder only when one is printed"
        );
    }

    #[test]
    fn the_folder_of_the_hits_is_the_longest_folder_that_holds_each_of_them() {
        assert_eq!(common_folder(&["/m/a/x.md", "/m/a/b/y.md"]), Some("/m/a/"));
        assert_eq!(
            common_folder(&["/m/ab/x.md", "/m/ac/y.md"]),
            Some("/m/"),
            "a folder is whole, not a shared prefix of two names"
        );
        assert_eq!(
            common_folder(&["/a/x.md", "/b/y.md"]),
            None,
            "the root is no folder"
        );
        assert_eq!(common_folder(&["/m/a/x.md"]), Some("/m/a/"));
    }

    #[test]
    fn once_the_budget_is_spent_a_hit_below_a_folder_shows_its_first_line_under_its_path() {
        let folder = folder_of(MIN_SAVED_CHARS + 40);
        let big = format!("| {} |", "b".repeat(LISTING_BUDGET_CHARS - 4));
        let text = render_text(&[result(
            "/notes/*",
            vec![
                hit_with(&format!("{folder}a/1.md"), &big),
                hit_with(&format!("{folder}b/2.md"), "tiny"),
            ],
        )]);
        assert!(
            text.contains(&format!("\n  - b/2.md\n    tiny  {OVERFLOW_MARKER}\n")),
            "{text}"
        );
    }

    #[test]
    fn a_group_with_a_note_does_not_move_the_previews_of_the_next_group() {
        // The daemon sends a note with no hits. A note with hits must still not
        // give its previews to the hits of a later group.
        let noted = SearchResult {
            hits: vec![hit_with("/tmp/m/mcp/x.md", "the note's own preview")],
            ..no_search("/mcp/deepwiki/*")
        };
        let text = render_text(&[
            noted,
            result("/memory/*", vec![hit_with("/tmp/m/a.md", "mine")]),
        ]);
        assert!(text.contains("\n  /tmp/m/a.md\n    mine\n"), "{text}");
        assert!(!text.contains("the note's own preview"), "{text}");
    }

    #[test]
    fn logging_a_completed_search_does_not_recreate_a_deleted_mount() {
        let root = std::path::Path::new("/tmp")
            .join(format!("stash-search-removed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
        let args = SearchArgs {
            name: "gone".into(),
            query: "query".into(),
            path: vec!["/local/local".into()],
            top_k: 10,
            json: false,
        };

        log_invocation(&args, &[], &home);

        assert!(!home.mount_dir("gone").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
