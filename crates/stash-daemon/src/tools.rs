//! `Tools` and `Call`: the tools of a serving mount's sources, and one call of
//! one tool, whose result the mount writes under its source.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Instant, SystemTime};

use serde_json::Value;
use stash_backend::{CallFailure, CallFolder, Capability, shown};
use stash_core::{CallWritten, Index, MountDir, SourceSpec};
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
    let folder_dir = mount_point
        .join(spec.root.to_string())
        .join(&folder.dir)
        .display()
        .to_string();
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
                    dir: folder_dir,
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
    let total = folder.files.len();
    let missing = total - written.placed.len();
    let result = CallResult {
        shown: shown_of(&folder_dir, &folder, &written),
        dir: folder_dir,
        files: (written.placed.iter())
            .map(|path| mount_point.join(path.to_string()).display().to_string())
            .collect(),
        is_error: folder.is_error(),
    };
    // A file that is too large is not saved, and the preview of it is all
    // that the agent gets; a file that is missing for another reason is a
    // failed write.
    let result = if missing == written.too_large.len() {
        result
    } else {
        result.unwritten(&format!("{missing} of {total} files could not be placed"))
    };
    Ok(Called {
        content: content(&result),
        result,
    })
}

/// What `tool call` prints of `folder`, whose files `written` placed.
fn shown_of(dir: &str, folder: &CallFolder, written: &CallWritten) -> String {
    let prefix = format!("{}/", folder.dir);
    let files: Vec<(&str, &[u8])> = folder
        .files
        .iter()
        .map(|file| {
            let name = file.path.strip_prefix(&prefix).unwrap_or(&file.path);
            (name, file.bytes.as_slice())
        })
        .collect();
    let lost: Vec<String> = written.too_large.iter().map(ToString::to_string).collect();
    let lost: Vec<&str> = (lost.iter())
        .map(|path| path.strip_prefix(&prefix).unwrap_or(path))
        .collect();
    let unsaved = shown::Unsaved {
        names: &lost,
        max_file_bytes: written.max_file_bytes,
    };
    shown::call_output_unsaved(dir, &files, &folder.summary, folder.is_error(), unsaved)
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
    use stash_backend::{
        AdditionalFile, AnySource, BackendError, BackendErrorKind, CallFolder, HydrationPlan,
        ToolEntry,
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
            if tool == "escape" {
                return Ok(CallFolder {
                    dir: "_tools_results/escape/1".into(),
                    files: vec![AdditionalFile {
                        path: "../outside".into(),
                        bytes: Vec::new(),
                    }],
                    summary: "done".into(),
                    failure: None,
                });
            }
            if tool == "fails" {
                return Ok(CallFolder {
                    dir: "_tools_results/fails/1".into(),
                    files: Vec::new(),
                    summary: "error: the tool failed".into(),
                    failure: Some(CallFailure::Flagged(BackendErrorKind::Other)),
                });
            }
            if tool == "times_out" {
                return Ok(CallFolder {
                    dir: "_tools_results/times_out/1".into(),
                    files: Vec::new(),
                    summary: "error: timed out".into(),
                    failure: Some(CallFailure::Unanswered(no_answer())),
                });
            }
            if tool == "partial" {
                let dir = "_tools_results/partial/1".to_string();
                return Ok(CallFolder {
                    files: vec![
                        AdditionalFile {
                            path: format!("{dir}/call_metadata.json"),
                            bytes: br#"{"content":[{"type":"text"}]}"#.to_vec(),
                        },
                        AdditionalFile {
                            path: format!("{dir}/content/1.txt"),
                            bytes: b"found 3 issues".to_vec(),
                        },
                        AdditionalFile {
                            path: "../outside".into(),
                            bytes: Vec::new(),
                        },
                    ],
                    dir,
                    summary: "found 3 issues".to_string(),
                    failure: None,
                });
            }
            if tool == "text" {
                let dir = "_tools_results/text/1".to_string();
                return Ok(CallFolder {
                    files: vec![
                        AdditionalFile {
                            path: format!("{dir}/call_metadata.json"),
                            bytes: br#"{"content":[{"type":"text"}]}"#.to_vec(),
                        },
                        AdditionalFile {
                            path: format!("{dir}/content/1.txt"),
                            bytes: b"found 3 issues: #7, #8, #9".to_vec(),
                        },
                    ],
                    dir,
                    summary: "found 3 issues: #7, #8, #9".to_string(),
                    failure: None,
                });
            }
            if tool == "big" {
                return Ok(big());
            }
            if tool == "big_and_escape" {
                let mut folder = big();
                folder.files.push(AdditionalFile {
                    path: "../outside".into(),
                    bytes: Vec::new(),
                });
                return Ok(folder);
            }
            if tool != "search" {
                return Err(
                    BackendError::unsupported().with_code(format!("no tool is named {tool}"))
                );
            }
            let dir = "_tools_results/search/1".to_string();
            Ok(CallFolder {
                files: vec![
                    AdditionalFile {
                        path: format!("{dir}/call_metadata.json"),
                        bytes: input.to_string().into_bytes(),
                    },
                    AdditionalFile {
                        path: format!("{dir}/content/1.txt"),
                        bytes: b"found 3".to_vec(),
                    },
                ],
                dir,
                summary: "found 3".to_string(),
                failure: None,
            })
        }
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
            files: vec![
                AdditionalFile {
                    path: format!("{dir}/call_metadata.json"),
                    bytes: br#"{"content":[{"type":"text"}]}"#.to_vec(),
                },
                AdditionalFile {
                    path: format!("{dir}/content/1.txt"),
                    bytes: text.into_bytes(),
                },
            ],
            dir,
            summary: "line 1 of the result".to_string(),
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
}
