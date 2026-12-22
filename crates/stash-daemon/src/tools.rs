//! `Tools` and `Call`: the tools of a serving mount's sources, and one call of
//! one tool, whose result the mount writes under its source.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Instant, SystemTime};

use serde_json::Value;
use stash_backend::{CallFailure, CallFolder, Capability, shown};
use stash_core::{CallOutcome, CallWritten, Index, MountDir, SourceSpec};
use stash_path::{MountRoot, StashDirPath, StashFilePath};
use tokio::sync::Mutex;

use crate::control::{CallResult, ToolInfo};
use crate::telemetry::Content;

/// Each tool of `sources`, or of the source named `source`, sorted by source
/// name and then tool name, a to z whatever the case, with its file under
/// `mount_point`.
pub(crate) fn list(
    sources: &[SourceSpec],
    mount_point: &Path,
    mount: &str,
    source: Option<&str>,
) -> Result<Vec<ToolInfo>, String> {
    let sources = match source {
        Some(wanted) => vec![serving(sources, mount, wanted)?.1],
        None => sources.iter().collect(),
    };
    let mut tools = Vec::new();
    for spec in sources {
        let name = spec.root.split().1.to_string();
        let folder = mount_point.join(spec.root.to_string());
        tools.extend(spec.source.tools().iter().map(|tool| ToolInfo {
            source: name.clone(),
            tool: tool.name.clone(),
            description: tool.description.clone(),
            schema_file: folder.join(tool.schema_file()).display().to_string(),
        }));
    }
    tools.sort_by_cached_key(|tool| {
        (
            tool.source.to_lowercase(),
            tool.tool.to_lowercase(),
            tool.tool.clone(),
        )
    });
    Ok(tools)
}

/// What the server of each of `sources`, or of the source named `source`,
/// says about how to use it, by the name of the source. A source whose server
/// says nothing has no entry. [`list`] refuses a `source` that the mount does
/// not serve.
pub(crate) fn instructions(
    sources: &[SourceSpec],
    source: Option<&str>,
) -> BTreeMap<String, String> {
    sources
        .iter()
        .map(|spec| (spec.root.split().1.to_string(), spec))
        .filter(|(name, _)| source.is_none_or(|wanted| name == wanted))
        .filter_map(|(name, spec)| Some((name, spec.source.instructions()?)))
        .collect()
}

/// What `call` answers, and what the tool returned for the content counters.
#[derive(Debug)]
pub(crate) struct Called {
    pub(crate) result: CallResult,
    pub(crate) content: Content,
}

/// Call `tool` of the source named `source` one time, and write its result
/// under the source. Only what stops the call is an error. After the tool
/// runs, a write that fails is a failed result, so the caller never calls the
/// tool again for a result that only failed to be written. A call logs no
/// input or output of the tool: an answer logs its bytes at `INFO`, and a
/// failure logs its error at `WARN`. For an answer that the tool flagged, that
/// error is the summary.
pub(crate) async fn call(
    sources: &[SourceSpec],
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
    mount: &str,
    source: &str,
    tool: &str,
    input: &Value,
) -> Result<Called, String> {
    let mount_point = &dir.root;
    let (index, spec) = serving(sources, mount, source)?;
    if !spec.source.can(Capability::Invoke) {
        return Err(format!(
            "{source} has no tools to call (`stash tool list {mount}` lists the tools)"
        ));
    }
    let started = Instant::now();
    let invoked = spec.source.invoke(tool, input, SystemTime::now()).await;
    let (root, ms) = (&spec.root, started.elapsed().as_millis());
    let folder = invoked.map_err(|error| {
        tracing::warn!("{root}: tool {tool} failed in {ms} ms: {error}");
        stash_backend::finish(&tracing::Span::current(), error.kind.label());
        format!("{source}/{tool}: {error}")
    })?;
    if let Some(failure) = &folder.failure {
        // The call ran, and failed: the tool says so (`flagged_kind`), or no answer
        // came. The operation ends with the kind of that failure.
        stash_backend::finish(&tracing::Span::current(), failure.kind().label());
    }
    let retrieved_bytes = folder.content_bytes() as u64;
    let answered = |is_error: bool| {
        tracing::info!(
            "{root}: tool {tool}: {retrieved_bytes} bytes in {ms} ms, is_error {is_error}"
        );
    };
    match &folder.failure {
        None => answered(false),
        Some(CallFailure::Flagged(_)) => {
            answered(true);
            let summary = &folder.summary;
            tracing::warn!("{root}: tool {tool} reported an error in {ms} ms: {summary}");
        }
        Some(CallFailure::Unanswered(error)) => {
            tracing::warn!("{root}: tool {tool} got no answer in {ms} ms: {error}");
        }
    }
    let absolute = |dir: &str| mount_point.join(dir).display().to_string();
    let content = |result: &CallResult| Content {
        source: index,
        retrieved_bytes,
        surfaced_bytes: result.shown.len() as u64,
    };
    let written =
        match stash_core::write_call_result(sources, files, dir, &spec.root, &folder).await {
            Ok(written) => written,
            Err(why) => {
                let result = CallResult {
                    shown: String::new(),
                    dir: absolute(&spec.root.to_string()),
                    files: Vec::new(),
                    is_error: folder.is_error(),
                }
                .unwritten(&why);
                return Ok(Called {
                    content: content(&result),
                    result,
                });
            }
        };
    let shown_dir = display_dir(&spec.root, &written);
    let total = folder.records.len();
    let placed = written.placed().count();
    let too_large = (written.outcomes.iter())
        .filter(|outcome| **outcome == CallOutcome::TooLarge)
        .count();
    let folder_dir = absolute(&shown_dir.to_string());
    let missing = total - placed;
    let result = CallResult {
        shown: shown_of(
            &folder_dir,
            mount_point,
            &spec.root,
            &shown_dir,
            &folder,
            &written,
        ),
        dir: folder_dir,
        files: (written.placed())
            .map(|path| mount_point.join(path.to_string()).display().to_string())
            .collect(),
        is_error: folder.is_error(),
    };
    // A file that is too large is not saved, and the preview of it is all
    // that the agent gets; a file that is missing for another reason is a
    // failed write.
    let result = if missing == too_large {
        result
    } else {
        result.unwritten(&format!("{missing} of {total} files could not be placed"))
    };
    Ok(Called {
        content: content(&result),
        result,
    })
}

/// The folder that the output of a call names: the deepest one that holds
/// each file that the mount placed, or the source root when it placed none.
fn display_dir(root: &MountRoot, written: &CallWritten) -> StashDirPath {
    deepest_common(written.placed().map(StashFilePath::parent))
        .unwrap_or_else(|| root.path().clone())
}

/// The path of `path` in `dir`, by its names; `None` when `dir` does not hold
/// it.
fn relative(dir: &StashDirPath, path: &StashFilePath) -> Option<String> {
    let rest = path.parent().strip_prefix(dir)?;
    Some(if rest.is_root() {
        path.file_name().to_string()
    } else {
        format!("{rest}/{}", path.file_name())
    })
}

/// What `tool call` prints of `folder`, whose records `written` placed: each
/// file by its path in `dir`, or by its absolute path when `dir` does not hold
/// it. A file too large to save shows by the path where it would be, and a
/// file that the mount did not place for another reason does not show.
fn shown_of(
    folder_dir: &str,
    mount_point: &Path,
    root: &MountRoot,
    dir: &StashDirPath,
    folder: &CallFolder,
    written: &CallWritten,
) -> String {
    let name = |path: &StashFilePath| {
        relative(dir, path)
            .unwrap_or_else(|| mount_point.join(path.to_string()).display().to_string())
    };
    // An outcome for each record, so a record with none counts as one that
    // the mount did not place.
    let outcome = |n: usize| written.outcomes.get(n).unwrap_or(&CallOutcome::NotPlaced);
    let mut named = Vec::new();
    for (n, record) in folder.records.iter().enumerate() {
        match outcome(n) {
            CallOutcome::Placed(path) => named.push((n, name(path), false)),
            CallOutcome::TooLarge => {
                named.push((n, name(&root.join_file(&record.entry.path)), true));
            }
            CallOutcome::NotPlaced => {}
        }
    }
    let files: Vec<shown::ShownFile> = (named.iter())
        .filter_map(|(n, name, _)| {
            let record = folder.records.get(*n)?;
            Some(shown::ShownFile {
                name,
                bytes: (record.entry.content.as_ref())
                    .map_or(&[][..], |content| &content.bytes[..]),
                presentation: record.presentation,
                preview: record.entry.preview.as_deref().unwrap_or_default(),
                role: record.role,
            })
        })
        .collect();
    let lost: Vec<&str> = (named.iter())
        .filter(|(_, _, too_large)| *too_large)
        .map(|(_, name, _)| name.as_str())
        .collect();
    let unsaved = shown::Unsaved {
        names: &lost,
        max_file_bytes: written.max_file_bytes,
    };
    shown::call_output_unsaved(
        folder_dir,
        &files,
        &folder.summary,
        folder.is_error(),
        unsaved,
    )
}

/// The deepest folder that holds each of `dirs`, by their names; `None` for no
/// folder.
fn deepest_common<'a>(mut dirs: impl Iterator<Item = &'a StashDirPath>) -> Option<StashDirPath> {
    let first = dirs.next()?.names();
    let depth = dirs.fold(first.len(), |depth, dir| {
        (first.iter().zip(dir.names()))
            .take(depth)
            .take_while(|(a, b)| a == b)
            .count()
    });
    Some(StashDirPath::from_names(first.iter().take(depth).cloned()))
}

/// The source named `name`. A source that the mount does not serve, because
/// it is not in the config or did not start, is an error.
fn serving<'s>(
    sources: &'s [SourceSpec],
    mount: &str,
    name: &str,
) -> Result<(usize, &'s SourceSpec), String> {
    sources
        .iter()
        .enumerate()
        .find(|(_, spec)| spec.root.split().1.as_str() == name)
        .ok_or_else(|| {
            format!(
                "mount {mount:?} serves no source {name:?}; its `_sources` folder shows each source, and why one failed"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use serde_json::json;
    use stash_backend::testing::call_file;
    use stash_backend::{
        AnySource, BackendEntry, BackendError, BackendErrorKind, BackendFilePath, CallFolder,
        Content, HydrationPlan, Presentation, RecordRole, RenderedRecord, ToolEntry,
    };
    use stash_core::testing::Served;
    use stash_path::{MountRoot, PathSegment, StashDirPath};

    /// A source with `tools` to list, that calls one tool, `search`, when
    /// `can_call` is true.
    struct Tools {
        can_call: bool,
        tools: Vec<ToolEntry>,
    }

    /// A source whose server says `0` about how to use it.
    struct Says(&'static str);

    #[async_trait::async_trait]
    impl AnySource for Says {
        fn can(&self, _capability: Capability) -> bool {
            false
        }

        fn instructions(&self) -> Option<String> {
            Some(self.0.to_string())
        }
    }

    #[async_trait::async_trait]
    impl AnySource for Tools {
        fn can(&self, capability: Capability) -> bool {
            self.can_call && capability == Capability::Invoke
        }

        fn tools(&self) -> &[ToolEntry] {
            &self.tools
        }

        async fn invoke(
            &self,
            tool: &str,
            input: &Value,
            _at: SystemTime,
        ) -> stash_backend::Result<CallFolder> {
            if let Some(folder) = no_content(tool) {
                return Ok(folder);
            }
            if tool == "partial" {
                let dir = "_tools_results/partial/1".to_string();
                return Ok(CallFolder {
                    records: vec![
                        metadata(&dir, br#"{"content":[{"type":"text"}]}"#),
                        content(&dir, "content/1.txt", b"found 3 issues"),
                        unplaced(),
                    ],
                    summary: "found 3 issues".to_string(),
                    failure: None,
                });
            }
            if tool == "text" {
                let dir = "_tools_results/text/1".to_string();
                return Ok(CallFolder {
                    records: vec![
                        metadata(&dir, br#"{"content":[{"type":"text"}]}"#),
                        content(&dir, "content/1.txt", b"found 3 issues: #7, #8, #9"),
                    ],
                    summary: "found 3 issues: #7, #8, #9".to_string(),
                    failure: None,
                });
            }
            if tool == "big" {
                return Ok(big());
            }
            if tool == "big_and_escape" {
                let mut folder = big();
                folder.records.push(unplaced());
                return Ok(folder);
            }
            if tool == "own_layout" {
                return Ok(own_layout_folder());
            }
            if tool != "search" {
                return Err(
                    BackendError::unsupported().with_code(format!("no tool is named {tool}"))
                );
            }
            let dir = "_tools_results/search/1".to_string();
            Ok(CallFolder {
                records: vec![
                    metadata(&dir, input.to_string().as_bytes()),
                    content(&dir, "content/1.txt", b"found 3"),
                ],
                summary: "found 3".to_string(),
                failure: None,
            })
        }
    }

    /// The `call_metadata.json` of the folder `dir`.
    fn metadata(dir: &str, bytes: &[u8]) -> RenderedRecord {
        call_file(
            &format!("{dir}/call_metadata.json"),
            bytes,
            RecordRole::Metadata,
        )
    }

    /// The file `name` of the folder `dir`.
    fn content(dir: &str, name: &str, bytes: &[u8]) -> RenderedRecord {
        call_file(&format!("{dir}/{name}"), bytes, RecordRole::Content)
    }

    /// A file that the mount does not place: a record with no content.
    fn unplaced() -> RenderedRecord {
        let mut record = call_file("unplaced.txt", b"", RecordRole::Content);
        record.entry.content = None;
        record.lifecycle = stash_backend::RecordLifecycle::Refreshed;
        record
    }

    /// The error of the call of `times_out`, which got no answer. It is longer
    /// than each cut of an error, so a line that holds it holds it whole.
    fn no_answer() -> BackendError {
        BackendError::timeout().with_code(format!(
            "the call did not finish within 300 s; the server may still run it{}",
            " and more".repeat(30)
        ))
    }

    /// A text result of 34.1 KiB, more than `tool call` prints whole.
    fn big() -> CallFolder {
        let dir = "_tools_results/big/1".to_string();
        let text: String = (1..=1500)
            .map(|n| format!("line {n} of the result\n"))
            .collect();
        CallFolder {
            records: vec![
                metadata(&dir, br#"{"content":[{"type":"text"}]}"#),
                content(&dir, "content/1.txt", text.as_bytes()),
            ],
            summary: "line 1 of the result".to_string(),
            failure: None,
        }
    }

    /// The result of a tool whose call writes no content: one whose file the
    /// mount does not place, one that the tool flags as failed, and one that
    /// gets no answer.
    fn no_content(tool: &str) -> Option<CallFolder> {
        Some(match tool {
            "escape" => CallFolder {
                records: vec![unplaced()],
                summary: "done".into(),
                failure: None,
            },
            "fails" => CallFolder {
                records: Vec::new(),
                summary: "error: the tool failed".into(),
                failure: Some(CallFailure::Flagged(BackendErrorKind::Other)),
            },
            "times_out" => CallFolder {
                records: Vec::new(),
                summary: "error: timed out".into(),
                failure: Some(CallFailure::Unanswered(no_answer())),
            },
            _ => return None,
        })
    }

    /// A result in the kind's own layout, which prints only its page.
    fn own_layout_folder() -> CallFolder {
        let record = |id: &str, path: &str, bytes: &[u8], presentation: Presentation| {
            let mut entry = BackendEntry::new(id, BackendFilePath::parse(path).unwrap())
                .with_content(Content::new(bytes.to_vec()));
            entry.preview = Some("the node".to_string());
            RenderedRecord {
                entry,
                presentation,
                lifecycle: stash_backend::RecordLifecycle::Refreshed,
                role: RecordRole::Content,
            }
        };
        CallFolder {
            records: vec![
                record(
                    "page",
                    "graph/search/page.md",
                    b"# the page",
                    Presentation::Inline,
                ),
                record(
                    "node-a",
                    "graph/nodes/a.md",
                    b"# the node",
                    Presentation::Reference,
                ),
            ],
            summary: "done".to_string(),
            failure: None,
        }
    }

    fn tool(name: &str) -> ToolEntry {
        ToolEntry {
            name: name.to_string(),
            description: None,
            arguments: String::new(),
            stem: name.to_string(),
            schema: Vec::new(),
            read_only: false,
        }
    }

    fn spec(name: &str, source: impl AnySource + 'static) -> SourceSpec {
        let root = MountRoot::under(
            StashDirPath::parse("mcp").unwrap(),
            PathSegment::new(name).unwrap(),
        );
        SourceSpec::new(root, Arc::new(source), HydrationPlan::default())
    }

    async fn served() -> Served {
        Served::of(vec![
            spec(
                "issues",
                Tools {
                    can_call: true,
                    tools: vec![tool("search"), tool("Delete"), tool("fails")],
                },
            ),
            spec(
                "memory",
                Tools {
                    can_call: false,
                    tools: vec![tool("recall")],
                },
            ),
        ])
        .await
    }

    #[test]
    fn the_instructions_are_of_each_source_whose_server_gave_some() {
        let silent = Tools {
            can_call: true,
            tools: vec![tool("search")],
        };
        let sources = [
            spec("issues", silent),
            spec("finance", Says("Give each ticker in upper case.")),
            spec("news", Says("Ask for one day at a time.")),
        ];

        let all = instructions(&sources, None);
        let named = instructions(&sources, Some("finance"));
        let silent = instructions(&sources, Some("issues"));

        let finance = (
            "finance".to_string(),
            "Give each ticker in upper case.".to_string(),
        );
        let news = ("news".to_string(), "Ask for one day at a time.".to_string());
        assert_eq!(all, BTreeMap::from([finance.clone(), news]));
        assert_eq!(named, BTreeMap::from([finance]), "only the named source");
        assert!(silent.is_empty(), "{silent:?}");
    }

    #[tokio::test]
    async fn tools_are_listed_by_source_then_name_with_their_schema_file() {
        let served = served().await;
        let at = Path::new("/tmp/ctx");

        let all = list(&served.sources, at, "team", None).unwrap();
        let one = list(&served.sources, at, "team", Some("memory")).unwrap();
        let unknown = list(&served.sources, at, "team", Some("nope"));

        let names: Vec<String> = all
            .iter()
            .map(|t| format!("{}/{}", t.source, t.tool))
            .collect();
        assert_eq!(
            names,
            [
                "issues/Delete",
                "issues/fails",
                "issues/search",
                "memory/recall"
            ]
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].schema_file, "/tmp/ctx/mcp/memory/_tools/recall.json");
        assert!(unknown.unwrap_err().contains("serves no source \"nope\""));
    }

    #[tokio::test]
    async fn a_call_writes_its_folder_under_the_source_before_it_returns() {
        let served = served().await;
        let at = &served.dir;

        let called = call(
            &served.sources,
            &served.files,
            at,
            "team",
            "issues",
            "search",
            &json!({ "q": "bug" }),
        )
        .await
        .unwrap();
        let (result, content) = (called.result, called.content);

        let dir = at.root.join("mcp/issues/_tools_results/search/1");
        assert_eq!(
            result,
            CallResult {
                dir: dir.display().to_string(),
                files: vec![
                    dir.join("call_metadata.json").display().to_string(),
                    dir.join("content/1.txt").display().to_string(),
                ],
                shown: "found 3\n".into(),
                is_error: false,
            }
        );
        assert_eq!(
            std::fs::read(dir.join("content/1.txt")).unwrap(),
            b"found 3"
        );
        assert_eq!(
            (content.retrieved_bytes, content.surfaced_bytes),
            (7, 8),
            "the bytes of content/1.txt, which call_metadata.json is not, and the \
             printed text with its newline"
        );
    }

    #[tokio::test]
    async fn a_call_surfaces_the_bytes_of_the_text_that_tool_call_prints() {
        let served = served().await;

        let called = call(
            &served.sources,
            &served.files,
            &served.dir,
            "team",
            "issues",
            "text",
            &json!({}),
        )
        .await
        .unwrap();

        assert_eq!(called.result.shown, "found 3 issues: #7, #8, #9\n");
        assert_eq!(
            called.content.surfaced_bytes,
            called.result.shown.len() as u64
        );
    }

    #[tokio::test]
    async fn a_laid_out_result_prints_only_its_inline_files_and_writes_each_file() {
        let served = served().await;

        let called = call(
            &served.sources,
            &served.files,
            &served.dir,
            "team",
            "issues",
            "own_layout",
            &json!({}),
        )
        .await
        .unwrap();

        let shown = &called.result.shown;
        assert!(shown.contains("# the page"), "{shown}");
        assert!(!shown.contains("# the node"), "{shown}");
        assert!(shown.contains("  search/page.md  nodes/a.md\n"), "{shown}");
        assert!(
            !shown.contains("the node"),
            "no preview prints next to a page: {shown}"
        );
        assert_eq!(called.result.files.len(), 2, "{:?}", called.result.files);
    }

    #[tokio::test]
    async fn a_result_with_a_file_that_was_not_placed_surfaces_only_its_error_line() {
        let served = served().await;

        let called = call(
            &served.sources,
            &served.files,
            &served.dir,
            "team",
            "issues",
            "partial",
            &json!({}),
        )
        .await
        .unwrap();

        assert_eq!(
            called.result.shown,
            "error: the result was not written: 1 of 3 files could not be placed\n",
            "`tool call` prints only why the result was not written"
        );
        assert_eq!(
            called.content.surfaced_bytes,
            called.result.shown.len() as u64
        );
    }

    /// A served mount whose cache holds 64 KiB, with the source `issues`.
    async fn small_cache() -> Served {
        let source = Tools {
            can_call: true,
            tools: vec![tool("big"), tool("big_and_escape")],
        };
        let budget = stash_core::Limits {
            max_bytes: 64 * 1024,
            ..stash_core::testing::LIMITS
        };
        Served::with(vec![spec("issues", source)], Vec::new(), budget).await
    }

    #[tokio::test]
    async fn a_result_larger_than_a_quarter_of_the_cache_keeps_its_preview_and_says_why_it_was_not_saved()
     {
        let served = small_cache().await;

        let called = call(
            &served.sources,
            &served.files,
            &served.dir,
            "team",
            "issues",
            "big",
            &json!({}),
        )
        .await
        .unwrap();

        let shown = &called.result.shown;
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines.get(1..3),
            Some(
                &[
                    "  call_metadata.json",
                    "error: content/1.txt (34.1 KiB) is larger than 16 KiB \
                     (25% of cache_max_bytes), so it was not saved"
                ][..]
            ),
            "the folder holds no content/1.txt, and the reason follows the folder: {shown}"
        );
        assert!(!shown.contains("in the folder above"), "{shown}");
        assert!(
            shown.contains("line 2 of the result"),
            "the preview: {shown}"
        );
        assert!(!called.result.is_error, "the tool ran");
    }

    #[tokio::test]
    async fn a_result_with_a_file_too_large_and_a_file_not_placed_is_a_failed_write() {
        let served = small_cache().await;

        let called = call(
            &served.sources,
            &served.files,
            &served.dir,
            "team",
            "issues",
            "big_and_escape",
            &json!({}),
        )
        .await
        .unwrap();

        assert_eq!(
            called.result.shown,
            "error: the result was not written: 2 of 3 files could not be placed\n"
        );
    }

    #[tokio::test]
    async fn a_call_that_cannot_start_is_an_error_that_says_why() {
        let served = served().await;
        let input = json!({});
        let call_of = |source, tool| {
            call(
                &served.sources,
                &served.files,
                &served.dir,
                "team",
                source,
                tool,
                &input,
            )
        };

        let unknown = call_of("nope", "search").await;
        let no_tools = call_of("memory", "recall").await;
        let no_tool = call_of("issues", "delete").await;

        assert!(unknown.unwrap_err().contains("serves no source \"nope\""));
        assert!(
            no_tools
                .unwrap_err()
                .contains("memory has no tools to call")
        );
        assert!(no_tool.unwrap_err().contains("issues/delete: "));
    }

    #[tokio::test]
    async fn a_result_that_cannot_be_written_is_still_a_call_that_ran() {
        let served = served().await;

        let result = call(
            &served.sources,
            &served.files,
            &served.dir,
            "team",
            "issues",
            "escape",
            &json!({}),
        )
        .await
        .expect("the tool ran, so the call is not an error")
        .result;

        assert_eq!(
            result.shown,
            "error: the result was not written: 1 of 1 files could not be placed\n"
        );
        assert!(result.files.is_empty());
        assert!(
            !result.is_error,
            "a result that was not written keeps the tool's own flag"
        );
    }

    #[tokio::test]
    async fn a_result_carries_whether_the_tool_reported_a_failure() {
        let served = served().await;
        let call_of = |tool| {
            call(
                &served.sources,
                &served.files,
                &served.dir,
                "team",
                "issues",
                tool,
                &serde_json::Value::Null,
            )
        };

        let failed = call_of("fails").await.unwrap().result;
        let normal = call_of("search").await.unwrap().result;

        assert!(failed.is_error, "the tool's `isError` reaches the caller");
        assert!(!normal.is_error);
    }

    /// The kept lines of the source at `root`, with the time of each call as `_`.
    fn logged(root: &str) -> Vec<String> {
        stash_telemetry::testing::lines_with(&format!("{root}: "))
            .into_iter()
            .map(|line| {
                let timed = line
                    .split_once(" in ")
                    .and_then(|(head, rest)| Some((head, rest.split_once(" ms")?)));
                match timed {
                    Some((head, (ms, tail))) if ms.parse::<u128>().is_ok() => {
                        format!("{head} in _ ms{tail}")
                    }
                    _ => line,
                }
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_answer_logs_one_info_line_and_each_failure_one_warn_line_with_no_input() {
        let _watch = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let served = Served::of(vec![spec(
            "logged",
            Tools {
                can_call: true,
                tools: Vec::new(),
            },
        )])
        .await;
        let input = json!({ "q": "a query that only this test sends" });

        for tool in ["text", "fails", "times_out", "Delete"] {
            let _ = call(
                &served.sources,
                &served.files,
                &served.dir,
                "team",
                "logged",
                tool,
                &input,
            )
            .await;
        }

        assert_eq!(
            logged("mcp/logged"),
            [
                "INFO mcp/logged: tool text: 26 bytes in _ ms, is_error false".to_string(),
                "INFO mcp/logged: tool fails: 0 bytes in _ ms, is_error true".to_string(),
                "WARN mcp/logged: tool fails reported an error in _ ms: error: the tool failed"
                    .to_string(),
                format!(
                    "WARN mcp/logged: tool times_out got no answer in _ ms: {}",
                    no_answer()
                ),
                "WARN mcp/logged: tool Delete failed in _ ms: unsupported operation \
                 (no tool is named Delete)"
                    .to_string(),
            ],
        );
        assert_eq!(
            stash_telemetry::testing::lines_with("a query that only this test sends"),
            Vec::<String>::new(),
            "no line holds the input"
        );
        assert_eq!(
            stash_telemetry::testing::lines_with("#7, #8, #9"),
            Vec::<String>::new(),
            "no line holds the output"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_planned_call_that_gets_no_answer_logs_its_whole_error() {
        let _watch = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let mut plan = HydrationPlan::default();
        plan.steps.push(stash_backend::Step::Invoke {
            tool: "times_out".to_string(),
            input: json!({}),
        });
        let root = MountRoot::under(
            StashDirPath::parse("mcp").unwrap(),
            PathSegment::new("planned").unwrap(),
        );
        let source = Tools {
            can_call: true,
            tools: vec![ToolEntry {
                read_only: true,
                ..tool("times_out")
            }],
        };

        let _served = Served::of(vec![SourceSpec::new(root, Arc::new(source), plan)]).await;

        assert_eq!(
            logged("mcp/planned"),
            [
                format!("WARN mcp/planned: tool times_out got no answer: {}", no_answer()),
                "WARN mcp/planned: hydration tool times_out failed: backend error (error: timed out)"
                    .to_string(),
            ],
            "the issue holds the summary that the digest shows, and the log the whole error"
        );
    }

    #[tokio::test]
    async fn a_tool_that_fails_or_is_unlisted_ends_the_operation_span_with_its_class() {
        use tracing::Instrument;
        let (spans, _guard) = stash_backend::spans::capture();
        let served = served().await;
        for tool in ["fails", "times_out", "Delete"] {
            let span = stash_backend::operation_span("tool_call");
            let _ = call(
                &served.sources,
                &served.files,
                &served.dir,
                "team",
                "issues",
                tool,
                &json!({}),
            )
            .instrument(span)
            .await;
        }

        let outcomes: Vec<_> = spans
            .take_named("operation")
            .iter()
            .map(|span| span.field("stash.outcome").map(str::to_owned))
            .collect();
        assert_eq!(
            outcomes,
            [
                Some("other".to_owned()),
                Some("timeout".to_owned()),
                Some("unsupported".to_owned())
            ],
            "a call that ran and failed ends with the kind of its failure; a refused call \
             keeps the kind of its error"
        );
    }

    /// The folder and the names that the output of a call shows when the
    /// mount placed its records at `placed`, under the source `memory`.
    fn shown_at(placed: &[&str]) -> (String, Vec<String>) {
        let root = MountRoot::from_segment(PathSegment::new("memory").unwrap());
        let written = CallWritten {
            outcomes: (placed.iter())
                .map(|path| CallOutcome::Placed(StashFilePath::parse(path).unwrap()))
                .collect(),
            max_file_bytes: 1024,
        };
        let dir = display_dir(&root, &written);
        let names = (written.placed())
            .map(|path| {
                let name = relative(&dir, path).expect("the folder holds each placed file");
                let joined = if dir.is_root() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                assert_eq!(
                    joined,
                    path.to_string(),
                    "the folder and the name give the path"
                );
                name
            })
            .collect();
        (dir.to_string(), names)
    }

    #[test]
    fn the_folder_of_a_call_is_the_deepest_one_that_holds_each_placed_file() {
        assert_eq!(
            shown_at(&["memory/notes.md"]),
            ("memory".into(), vec!["notes.md".into()])
        );
        assert_eq!(
            shown_at(&["memory/team/a.md", "memory/team/b.md"]),
            ("memory/team".into(), vec!["a.md".into(), "b.md".into()])
        );
        assert_eq!(
            shown_at(&["memory/team/a.md", "memory/notes.md"]),
            ("memory".into(), vec!["team/a.md".into(), "notes.md".into()])
        );
        assert_eq!(
            shown_at(&["memory/team/a.md", "memory/team-old/b.md"]),
            (
                "memory".into(),
                vec!["team/a.md".into(), "team-old/b.md".into()]
            ),
            "by names, not by a prefix of the text"
        );
        assert_eq!(
            shown_at(&[]),
            ("memory".into(), vec![]),
            "no file: the source root"
        );
    }

    #[test]
    fn a_record_that_keeps_its_older_path_shows_under_the_folder_where_it_is() {
        // The kind asked for `asked/for.md`, and the index kept the path of
        // the record that it already holds.
        let (dir, names) = shown_at(&["memory/notes.md"]);

        assert_eq!(dir, "memory");
        assert_eq!(names, ["notes.md"]);
    }
}
