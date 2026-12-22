//! A tool call's result as files, and its one-line summary (`shown::summary`).
//!
//! ```text
//! _tools_results/<tool-stem>/<yyyymmddThhmmssmmmZ>-<hash of tool and input>/
//!   call_metadata.json             the input, the error, and each block's facts
//!   content/structured.json        `structuredContent`, unwrapped
//!   content/<N>.<ext>              a block that has bytes
//!   content/<N>__<name>            an embedded resource
//!   content/<N>__<name>.link.json  a resource link, not fetched
//! ```
//!
//! The rules follow the MCP result shape and the habits of the common server
//! SDKs, so no server needs code of its own.

use std::collections::HashSet;
use std::time::SystemTime;

use base64::Engine as _;
use serde::Serialize;
use serde_json::{Map, Value, json};
use stash_path::{BackendDirPath, BackendFilePath, FileName, PathError};
use time::OffsetDateTime;

use crate::error::{BackendError, BackendErrorKind, Result};
use crate::file_projection::{
    AdditionalFile, Body, FileProjection, RecordLifecycle, Templates, Timestamp,
};
use crate::render::{content_id, entry, file_stem};
use crate::shown::size;
use crate::shown::summary::{self, Facts};
use crate::tools::{ContentBlock, ToolOutput};
use crate::types::BackendEntry;

/// The folder under a source root that holds the results of its tool calls.
pub const RESULTS_FOLDER: &str = "_tools_results";

pub(crate) const METADATA_FILE: &str = "call_metadata.json";
const STRUCTURED_FILE: &str = "content/structured.json";

/// The keys that SDKs wrap a whole result in: `{"result": X}` (FastMCP,
/// python-sdk), `{"content": X}`, `{"items": X}`, `{"entities": X}`.
const WRAPPER_KEYS: [&str; 4] = ["result", "content", "items", "entities"];

impl CallFolder {
    /// The bytes of the files that hold what the tool returned: each but the
    /// [`RecordRole::Metadata`] ones, which Stash wrote about the call.
    pub fn content_bytes(&self) -> usize {
        (self.records.iter())
            .filter(|record| record.role == RecordRole::Content)
            .filter_map(|record| record.entry.content.as_ref())
            .map(|content| content.bytes.len())
            .sum()
    }

    /// The call failed: no answer came, or the tool says that it failed.
    pub fn is_error(&self) -> bool {
        self.failure.is_some()
    }

    /// The output shows the call as a `_tools_results/` folder: each of its
    /// records is [`Presentation::Auto`].
    pub fn is_generic(&self) -> bool {
        (self.records.iter()).all(|record| record.presentation == Presentation::Auto)
    }
}

/// One call of a tool.
pub struct Invocation<'a> {
    /// The name that the source calls the tool by.
    pub tool: &'a str,
    /// The tool's file stem in `_tools/`, so that its results sit next to it.
    pub stem: &'a str,
    pub input: &'a Value,
    pub at: SystemTime,
}

/// The files of one call, each at a path under the source root.
#[derive(Debug)]
pub struct CallFolder {
    /// Each file of the call, in the order of the records of its answer.
    pub records: Vec<RenderedRecord>,
    /// One line for the agent: the error, the shape of the data, or its first
    /// lines (`shown::summary`).
    pub summary: String,
    /// Why the call failed. `None` for a call that worked.
    pub failure: Option<CallFailure>,
}

/// The answer of one tool call, as records ([`Invokes::invoke`](crate::Invokes::invoke)).
/// A kind with no layout of its own makes it with [`project`].
pub struct InvokeResult {
    /// Each record becomes a file at its `dir()` and `file_name()` under the
    /// source root.
    pub records: Vec<ProjectedRecord>,
    /// One line for the agent about the answer. `None` for an answer that its
    /// records tell.
    pub summary: Option<String>,
    /// Why the call failed. `None` for a call that worked.
    pub failure: Option<CallFailure>,
}

/// One record of an answer, how the output of the call shows its file, and
/// what it holds.
pub struct ProjectedRecord {
    pub projection: Box<dyn FileProjection>,
    pub presentation: Presentation,
    pub role: RecordRole,
}

/// How the output of a tool call shows the file of one record. It changes
/// only the output: each record is rendered and placed the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presentation {
    /// As the output of a `_tools_results/` folder shows its files: their
    /// whole text when it fits, else a preview of each. For the files of
    /// [`project`], which the mount places as snapshots.
    Auto,
    /// The whole file, within the budget of the output.
    Inline,
    /// The path of the file and its preview, on one line.
    Preview,
    /// The path of the file, grouped by its top folder with a count.
    Reference,
}

/// What the file of a record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordRole {
    /// What the tool returned.
    Content,
    /// What Stash wrote about the call, such as `call_metadata.json`. It is not
    /// counted as content that the tool returned.
    Metadata,
}

/// One record of an answer, rendered, as the mount places it.
#[derive(Debug)]
pub struct RenderedRecord {
    pub entry: BackendEntry,
    pub presentation: Presentation,
    /// How the mount keeps its file ([`FileProjection::lifecycle`]).
    pub lifecycle: RecordLifecycle,
    pub role: RecordRole,
}

impl CallFolder {
    /// The files of `result`, an answer to `call`, each record rendered. The
    /// output names the folder that holds them after the mount places them.
    /// A record that cannot render
    /// is an error, and so is an answer that has both [`Presentation::Auto`]
    /// records, which only [`project`] makes, and records of the kind's own
    /// layout.
    pub(crate) fn of(call: &Invocation, result: InvokeResult) -> Result<CallFolder> {
        let auto = |record: &ProjectedRecord| record.presentation == Presentation::Auto;
        if result.records.iter().any(auto) && !result.records.iter().all(auto) {
            return Err(BackendError::malformed(
                "the answer has both generic files and records of the kind's own layout",
            ));
        }
        let fetched_at = Timestamp(call.at);
        let records = (result.records.iter())
            .map(|record| {
                let projection = record.projection.as_ref();
                Ok(RenderedRecord {
                    entry: entry(projection, fetched_at)?,
                    presentation: record.presentation,
                    lifecycle: projection.lifecycle(),
                    role: record.role,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let summary = result.summary.unwrap_or_else(|| match &result.failure {
            Some(CallFailure::Unanswered(error)) => summary::unanswered(&error.to_string()),
            Some(CallFailure::Flagged(kind)) => summary::unanswered(kind.label()),
            None => String::new(),
        });
        Ok(CallFolder {
            records,
            summary,
            failure: result.failure,
        })
    }
}

/// Why a tool call failed.
#[derive(Debug)]
pub enum CallFailure {
    /// The tool answered, and said that it failed (`isError`). The kind comes
    /// from the answer (`ToolOutput::flagged_kind`).
    Flagged(BackendErrorKind),
    /// No answer came. The whole error, for the caller to log.
    Unanswered(BackendError),
}

impl CallFailure {
    /// The kind of this failure.
    pub fn kind(&self) -> BackendErrorKind {
        match self {
            CallFailure::Flagged(kind) => *kind,
            CallFailure::Unanswered(error) => error.kind,
        }
    }
}

/// The generic layout of a tool's answer, for a kind with no layout of its
/// own: the files of the `_tools_results/` folder of `call`, each a
/// [`Presentation::Auto`] record, with `call_metadata.json` as the
/// [`RecordRole::Metadata`] one. It takes an answer, also one in which the
/// tool says that it failed (`is_error`), or the error of a call that got no
/// answer, so a failed call still shows why it failed.
pub fn project(call: &Invocation, answer: &Result<ToolOutput>) -> InvokeResult {
    let dir = format!(
        "{RESULTS_FOLDER}/{}/{}",
        call.stem,
        call_id(call.tool, call.input, call.at)
    );
    let mut metadata = Map::new();
    metadata.insert("tool".into(), json!(call.tool));
    metadata.insert("input".into(), call.input.clone());
    metadata.insert(
        "called_at".into(),
        serde_json::to_value(Timestamp(call.at)).unwrap_or_default(),
    );
    let (files, summary, failure) = match answer {
        Err(error) => {
            let reason = error.to_string();
            let summary = summary::unanswered(&reason);
            metadata.insert("error".into(), json!(crate::shown::error(&reason)));
            let failure = CallFailure::Unanswered(error.clone());
            (Vec::new(), summary, Some(failure))
        }
        Ok(output) => {
            let written = write_output(output, &mut metadata);
            let summary = summary::of(&written.facts, output.is_error);
            let failure = output
                .is_error
                .then(|| CallFailure::Flagged(output.flagged_kind()));
            (written.files, summary, failure)
        }
    };
    metadata.insert("is_error".into(), json!(failure.is_some()));
    let file = |path: String, bytes: Vec<u8>, role: RecordRole| ProjectedRecord {
        projection: Box::new(ToolFile::new(path, bytes)),
        presentation: Presentation::Auto,
        role,
    };
    let mut records = vec![file(
        format!("{dir}/{METADATA_FILE}"),
        pretty(&Value::Object(metadata)),
        RecordRole::Metadata,
    )];
    records.extend(files.into_iter().map(|written| {
        file(
            format!("{dir}/{}", written.path),
            written.bytes,
            RecordRole::Content,
        )
    }));
    InvokeResult {
        records,
        summary: Some(summary),
        failure,
    }
}

/// The record type of the generic layout ([`project`]): one file of a
/// `_tools_results/` folder, its bytes as they are at a path under the source
/// root, as a snapshot that no refresh fetches again.
#[derive(Serialize)]
struct ToolFile {
    path: String,
    #[serde(skip)]
    parsed: std::result::Result<BackendFilePath, PathError>,
    #[serde(skip)]
    bytes: Vec<u8>,
}

static TOOL_FILE: Templates = Templates::preview_only("");
static SOURCE_ROOT: BackendDirPath = BackendDirPath::root();

impl ToolFile {
    fn new(path: String, bytes: Vec<u8>) -> Self {
        ToolFile {
            parsed: BackendFilePath::parse(&path),
            path,
            bytes,
        }
    }
}

impl FileProjection for ToolFile {
    fn templates(&self) -> &'static Templates {
        &TOOL_FILE
    }

    fn id(&self) -> &str {
        &self.path
    }

    fn file_name(&self) -> Result<FileName> {
        match &self.parsed {
            Ok(path) => Ok(path.file_name().clone()),
            Err(error) => Err(BackendError::malformed(format!(
                "{:?} is not a file path: {error}",
                self.path
            ))),
        }
    }

    fn dir(&self) -> &BackendDirPath {
        self.parsed
            .as_ref()
            .map_or(&SOURCE_ROOT, BackendFilePath::parent)
    }

    fn body(&self) -> Body<'_> {
        Body::Raw(&self.bytes)
    }

    fn lifecycle(&self) -> RecordLifecycle {
        RecordLifecycle::Snapshot
    }
}

/// `<yyyymmddThhmmssmmmZ>-<8 hex>`: the UTC time to the millisecond, so that
/// `ls` sorts calls by time, and a hash of the tool and its input, so that
/// calls with the same input share it. `serde_json` sorts object keys, so the
/// input's key order does not change the hash.
fn call_id(tool: &str, input: &Value, at: SystemTime) -> String {
    let at = OffsetDateTime::from(at);
    let id = content_id("call", &[tool, &input.to_string()]);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}{:03}Z-{}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond(),
        id.get(..8).unwrap_or(&id)
    )
}

/// The files of an answer, relative to the call folder, and the facts that
/// the summary reads.
struct Written {
    files: Vec<AdditionalFile>,
    facts: Facts,
}

fn write_output(output: &ToolOutput, metadata: &mut Map<String, Value>) -> Written {
    let structured = output.structured_content.as_ref().map(unwrap_one_key);
    // A text block that holds the same JSON keeps the server's exact bytes, and
    // a parse loses the digits of a number past 2^53, so the text wins.
    let keep_structured = structured
        .as_ref()
        .zip(output.structured_content.as_ref())
        .is_some_and(|((_, value), whole)| !copies_the_blocks(value, whole, &output.content));
    let mut written = Written {
        files: Vec::new(),
        facts: Facts::default(),
    };
    let mut blocks = Vec::new();
    for (n, block) in (1..).zip(&output.content) {
        let duplicate = keep_structured
            && block.kind == "text"
            && block
                .text
                .as_deref()
                .zip(structured.as_ref())
                .is_some_and(|(text, (_, value))| is_an_item_of(text, value));
        blocks.push(if duplicate {
            block_facts(block, Some(("duplicate_of", STRUCTURED_FILE)))
        } else {
            write_block(n, block, &mut written)
        });
    }
    metadata.insert("content".into(), Value::Array(blocks));
    match structured {
        Some((key, value)) if keep_structured => {
            // shortcut: a parse of `structuredContent` loses the digits of a
            // number past 2^53 when no text block holds its exact JSON; keep
            // the raw answer when a server needs it.
            written.files.push(AdditionalFile {
                path: STRUCTURED_FILE.into(),
                bytes: pretty(&value),
            });
            written.facts.json.insert(0, value);
            metadata.insert(
                "structured".into(),
                json!({ "file": STRUCTURED_FILE, "unwrapped": key }),
            );
        }
        _ => {
            metadata.insert("structured".into(), Value::Null);
        }
    }
    if !output.extra.is_empty() {
        metadata.insert("envelope".into(), Value::Object(output.extra.clone()));
    }
    written
}

/// The value inside an object whose one key is one of [`WRAPPER_KEYS`], and
/// that key; else the value itself.
fn unwrap_one_key(value: &Value) -> (Option<String>, Value) {
    match value
        .as_object()
        .and_then(|map| map.iter().next().filter(|_| map.len() == 1))
    {
        Some((key, inner)) if WRAPPER_KEYS.contains(&key.as_str()) => {
            (Some(key.clone()), inner.clone())
        }
        _ => (None, value.clone()),
    }
}

/// Whether `structured`, unwrapped, or as the server sent it (`whole`), only
/// repeats the content: a text block holds the same string or the same JSON,
/// or it is the content blocks themselves.
fn copies_the_blocks(structured: &Value, whole: &Value, content: &[ContentBlock]) -> bool {
    let mut texts = content
        .iter()
        .filter(|block| block.kind == "text")
        .filter_map(|block| block.text.as_deref());
    let same_blocks = serde_json::to_value(content).is_ok_and(|blocks| blocks == *structured);
    same_blocks
        || texts.any(|text| {
            structured
                .as_str()
                .is_some_and(|value| text.trim() == value.trim())
                || serde_json::from_str::<Value>(text)
                    .is_ok_and(|parsed| parsed == *structured || parsed == *whole)
        })
}

/// Whether `text` is the JSON of one item of `structured`, as an SDK writes
/// one text block for each item of a list.
fn is_an_item_of(text: &str, structured: &Value) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|parsed| {
        structured
            .as_array()
            .is_some_and(|items| items.contains(&parsed))
    })
}

/// The block's file, if it has bytes, and its facts for the metadata.
fn write_block(n: u32, block: &ContentBlock, written: &mut Written) -> Value {
    let file = match block.kind.as_str() {
        "text" => block
            .text
            .as_deref()
            .map(|text| Ok(text_file(n, text, written))),
        "image" | "audio" => binary_file(n, block, written),
        "resource" => resource_file(n, block, written),
        "resource_link" => Some(Ok(link_file(n, block, written))),
        _ => None,
    };
    match file {
        Some(Ok(file)) => {
            let mut facts = block_facts(block, Some(("file", &file.path)));
            if let Value::Object(map) = &mut facts {
                map.insert("bytes".into(), json!(file.bytes.len()));
            }
            written.files.push(file);
            facts
        }
        // The bytes have no file, so the metadata keeps them as they came.
        Some(Err(problem)) => {
            let mut facts = Value::Object(block.extra.clone());
            if let Value::Object(map) = &mut facts {
                map.insert("type".into(), json!(block.kind));
                map.insert("problem".into(), json!(problem));
            }
            facts
        }
        None => block_facts(block, None),
    }
}

/// A text block, as the server wrote it, with the extension that its content
/// shows: `json` for an object or an array. The bytes are not parsed and
/// written again, which would lose the digits of a large number.
fn text_file(n: u32, text: &str, written: &mut Written) -> AdditionalFile {
    let parsed = serde_json::from_str::<Value>(text)
        .ok()
        .filter(|value| value.is_object() || value.is_array());
    match parsed {
        Some(value) => {
            written.facts.json.push(value);
            AdditionalFile {
                path: format!("content/{n}.json"),
                bytes: text.as_bytes().to_vec(),
            }
        }
        None => {
            written.facts.text.get_or_insert_with(|| text.to_string());
            AdditionalFile {
                path: format!("content/{n}.{}", text_extension(text)),
                bytes: text.as_bytes().to_vec(),
            }
        }
    }
}

/// The extension that the text's content shows: `diff`, `csv`, `md`, or else
/// `txt`.
fn text_extension(text: &str) -> &'static str {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines
        .iter()
        .any(|line| line.starts_with("diff --git") || line.starts_with("@@ "))
    {
        return "diff";
    }
    let commas = |line: &&str| line.matches(',').count();
    if let Some(first) = lines.first()
        && lines.len() >= 2
        && commas(first) >= 1
        && lines.iter().all(|line| commas(line) == commas(first))
    {
        return "csv";
    }
    let markdown = |line: &&str| {
        let line = line.trim_start();
        line.starts_with('#')
            || line.starts_with("- ")
            || line.starts_with("* ")
            || line.starts_with("```")
            || line.contains("](")
    };
    if lines.iter().any(markdown) {
        return "md";
    }
    "txt"
}

/// An `image` or `audio` block: its base64 `data`, decoded.
fn binary_file(
    n: u32,
    block: &ContentBlock,
    written: &mut Written,
) -> Option<Result<AdditionalFile, String>> {
    let data = block.extra.get("data")?.as_str()?;
    let mime = block.extra.get("mimeType").and_then(Value::as_str);
    Some(decoded(data).map(|bytes| {
        let path = format!("content/{n}.{}", mime_extension(mime));
        written.facts.other.get_or_insert_with(|| {
            format!(
                "{}, {} → {path}",
                mime.unwrap_or(&block.kind),
                size(bytes.len())
            )
        });
        AdditionalFile { path, bytes }
    }))
}

/// A `resource` block: its `text`, or its base64 `blob`, named from its `uri`.
fn resource_file(
    n: u32,
    block: &ContentBlock,
    written: &mut Written,
) -> Option<Result<AdditionalFile, String>> {
    let resource = block.extra.get("resource")?;
    let mime = resource.get("mimeType").and_then(Value::as_str);
    let bytes = match (resource.get("text"), resource.get("blob")) {
        (Some(Value::String(text)), _) => Ok(text.as_bytes().to_vec()),
        (_, Some(Value::String(blob))) => decoded(blob),
        _ => return None,
    };
    let name = resource
        .get("uri")
        .and_then(Value::as_str)
        .and_then(uri_name);
    Some(bytes.map(|bytes| {
        let path = match name {
            Some(name) => format!("content/{n}__{name}"),
            None => format!("content/{n}.{}", mime_extension(mime)),
        };
        written.facts.other.get_or_insert_with(|| {
            format!(
                "{}, {} → {path}",
                mime.unwrap_or("resource"),
                size(bytes.len())
            )
        });
        AdditionalFile { path, bytes }
    }))
}

/// A `resource_link` block: its facts as JSON. Stash does not read
/// resources, so the link is not fetched.
fn link_file(n: u32, block: &ContentBlock, written: &mut Written) -> AdditionalFile {
    let name = block
        .extra
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            block
                .extra
                .get("uri")
                .and_then(Value::as_str)
                .and_then(uri_name)
        })
        .unwrap_or_else(|| "link".to_string());
    let path = format!("content/{n}__{}.link.json", safe_name(&name));
    let mut link = block.extra.clone();
    link.insert("fetched".into(), json!(false));
    let bytes = pretty(&Value::Object(link));
    let known = block
        .extra
        .get("size")
        .and_then(Value::as_u64)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .map(|bytes| format!("{}, ", size(bytes)))
        .unwrap_or_default();
    written
        .facts
        .other
        .get_or_insert_with(|| format!("resource link: {name} ({known}not fetched) → {path}"));
    AdditionalFile { path, bytes }
}

/// The block as `call_metadata.json` holds it: each of its fields, except the
/// bytes that went to a file, with one more fact.
fn block_facts(block: &ContentBlock, fact: Option<(&str, &str)>) -> Value {
    let mut facts = Map::new();
    facts.insert("type".into(), json!(block.kind));
    for (key, value) in &block.extra {
        match (key.as_str(), value) {
            ("data", _) => {}
            ("resource", Value::Object(resource)) => {
                let mut resource = resource.clone();
                resource.remove("text");
                resource.remove("blob");
                facts.insert(key.clone(), Value::Object(resource));
            }
            _ => {
                facts.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some((key, value)) = fact {
        facts.insert(key.into(), json!(value));
    }
    Value::Object(facts)
}

/// Standard base64, with or without its `=` padding.
const BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
);

/// The bytes of base64 `data`. Line breaks and spaces, as MIME base64 has, do
/// not count.
fn decoded(data: &str) -> Result<Vec<u8>, String> {
    let packed: String = data.split_ascii_whitespace().collect();
    BASE64
        .decode(packed)
        .map_err(|error| format!("the data is not base64: {error}"))
}

/// The last segment of a URI's path, without its query or fragment, made safe
/// as a file name.
fn uri_name(uri: &str) -> Option<String> {
    let path = uri.split(['?', '#']).next()?;
    let last = path.rsplit('/').find(|segment| !segment.is_empty())?;
    Some(safe_name(last))
}

fn safe_name(name: &str) -> String {
    file_stem(name, &mut HashSet::new())
}

/// The extension of a media type, or `bin`.
fn mime_extension(mime: Option<&str>) -> &'static str {
    let essence = mime
        .and_then(|mime| mime.split(';').next())
        .map(str::trim)
        .unwrap_or_default();
    match essence {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" => "ogg",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "text/html" => "html",
        _ => "bin",
    }
}

fn pretty(value: &Value) -> Vec<u8> {
    serde_json::to_vec_pretty(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    fn invocation(input: &Value) -> Invocation<'_> {
        Invocation {
            tool: "search_issues",
            stem: "search_issues",
            input,
            at: at(),
        }
    }

    #[test]
    fn the_content_of_a_call_is_every_file_but_its_metadata() {
        let output = serde_json::from_value(json!({
            "content": [text("hello")],
            "structuredContent": { "n": 1 }
        }))
        .unwrap();
        let input = json!({});
        let call = invocation(&input);

        let result = project(&call, &Ok(output));

        let roles: Vec<RecordRole> = result.records.iter().map(|record| record.role).collect();
        assert_eq!(
            roles,
            [
                RecordRole::Metadata,
                RecordRole::Content,
                RecordRole::Content
            ]
        );
        assert!(result.records.iter().all(|record| {
            record.presentation == Presentation::Auto
                && record.projection.lifecycle() == RecordLifecycle::Snapshot
        }));
        let folder = CallFolder::of(&call, result).unwrap();
        assert!(folder.is_generic());
        let structured = file(&folder, STRUCTURED_FILE).len();
        assert_eq!(folder.content_bytes(), "hello".len() + structured);
    }

    #[test]
    fn an_answer_with_generic_files_and_records_of_a_layout_is_an_error() {
        let input = json!({});
        let call = invocation(&input);
        let mut result = project(&call, &Err(BackendError::malformed("x")));
        result.records.push(ProjectedRecord {
            projection: Box::new(ToolFile::new("team/a.md".into(), b"a".to_vec())),
            presentation: Presentation::Inline,
            role: RecordRole::Content,
        });

        let error = CallFolder::of(&call, result).unwrap_err();

        assert!(error.to_string().contains("both generic files"), "{error}");
    }

    /// 2026-10-25T09:30:05Z.
    fn at() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_792_920_605)
    }

    fn folder(input: Value, result: Result<ToolOutput>) -> CallFolder {
        let call = invocation(&input);
        CallFolder::of(&call, project(&call, &result)).unwrap()
    }

    fn answered(result: Value) -> CallFolder {
        let output: ToolOutput = serde_json::from_value(result).unwrap();
        folder(json!({}), Ok(output))
    }

    /// The folder of the call: the folder of its `call_metadata.json`, its
    /// first file.
    fn dir(folder: &CallFolder) -> String {
        folder.records[0].entry.path.parent().to_string()
    }

    /// The paths of the folder's files, relative to the folder.
    fn paths(folder: &CallFolder) -> Vec<String> {
        (folder.records.iter())
            .map(|record| {
                let path = record.entry.path.to_string();
                path.strip_prefix(&format!("{}/", dir(folder)))
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn file<'a>(folder: &'a CallFolder, path: &str) -> &'a [u8] {
        let full = format!("{}/{path}", dir(folder));
        (folder.records.iter())
            .find(|record| record.entry.path.to_string() == full)
            .and_then(|record| record.entry.content.as_ref())
            .unwrap_or_else(|| panic!("no {path} in {:?}", paths(folder)))
            .bytes
            .as_ref()
    }

    fn metadata(folder: &CallFolder) -> Value {
        serde_json::from_slice(file(folder, METADATA_FILE)).unwrap()
    }

    fn text(text: &str) -> Value {
        json!({ "type": "text", "text": text })
    }

    #[test]
    fn a_call_folder_is_named_by_its_tool_its_time_and_a_hash_of_its_input() {
        let first = folder(json!({ "a": 1, "b": 2 }), Err(BackendError::malformed("x")));
        let reordered = folder(
            serde_json::from_str(r#"{"b": 2, "a": 1}"#).unwrap(),
            Err(BackendError::malformed("x")),
        );
        let other = folder(json!({ "a": 2 }), Err(BackendError::malformed("x")));

        let first_dir = dir(&first);
        let (time, hash) = first_dir
            .strip_prefix("_tools_results/search_issues/")
            .unwrap()
            .split_once('-')
            .unwrap();
        assert_eq!(time, "20261025T093005000Z");
        assert_eq!(hash.len(), 8);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
        assert_eq!(
            dir(&first),
            dir(&reordered),
            "the key order does not matter"
        );
        assert_ne!(dir(&first), dir(&other));
    }

    /// The message of each `WARN` event that `work` logs on this thread.
    fn warnings_of(work: impl FnOnce()) -> Vec<String> {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::{Context, SubscriberExt};

        struct Warnings(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                if *event.metadata().level() != tracing::Level::WARN {
                    return;
                }
                let mut message = String::new();
                event.record(
                    &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        if field.name() == "message" {
                            message = format!("{value:?}");
                        }
                    },
                );
                self.0.lock().unwrap().push(message);
            }
        }

        // It makes each call site ask the subscriber of this thread.
        let (_spans, _captured) = crate::spans::capture();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Warnings(Arc::clone(&warnings)));
        tracing::subscriber::with_default(subscriber, work);
        warnings.lock().unwrap().clone()
    }

    #[test]
    fn a_call_that_gets_no_answer_keeps_its_whole_error_for_the_caller_to_log() {
        let long = "x".repeat(5000);
        let mut failed = None;

        let warnings = warnings_of(|| {
            failed = Some(folder(
                json!({}),
                Err(BackendError::malformed(long.clone())),
            ));
        });

        match failed.unwrap().failure {
            Some(CallFailure::Unanswered(error)) => {
                assert_eq!(error, BackendError::malformed(long));
            }
            other => panic!("a call with no answer holds its error: {other:?}"),
        }
        assert!(
            warnings.is_empty(),
            "the caller logs the call once, with its source root: {warnings:?}"
        );
    }

    #[test]
    fn the_metadata_of_a_failed_call_holds_at_most_200_characters_of_the_error() {
        let failed = folder(json!({}), Err(BackendError::malformed("x".repeat(5000))));

        let error = metadata(&failed)["error"].as_str().unwrap().to_string();
        assert!(error.starts_with("malformed response (x"), "{error}");
        assert!(error.ends_with('…'), "{error}");
        assert_eq!(error.chars().count(), 201, "{error}");
    }

    #[test]
    fn a_failed_call_still_gives_a_folder_whose_metadata_and_summary_say_why() {
        let failed = folder(
            json!({ "q": "x" }),
            Err(BackendError::malformed(
                "the answer is larger than 1048576 bytes",
            )),
        );

        assert_eq!(
            failed.failure.as_ref().map(CallFailure::kind),
            Some(BackendErrorKind::Malformed)
        );
        assert_eq!(
            failed.summary,
            "error: malformed response (the answer is larger than 1048576 bytes)"
        );
        assert_eq!(paths(&failed), [METADATA_FILE]);
        let metadata = metadata(&failed);
        assert_eq!(
            metadata["error"],
            "malformed response (the answer is larger than 1048576 bytes)"
        );
        assert_eq!(metadata["is_error"], true);
        assert_eq!(metadata["input"], json!({ "q": "x" }));
        assert_eq!(metadata["called_at"], "2026-10-25T09:30:05Z");
    }

    #[test]
    fn a_failure_that_the_tool_reports_keeps_its_files_and_summarizes_its_first_lines() {
        let output = serde_json::from_value(json!({
            "content": [text("\nfailed to get issue: 404 Not Found\nmore")],
            "isError": true
        }))
        .unwrap();
        let failed = folder(json!({}), Ok(output));

        assert!(
            matches!(
                failed.failure,
                Some(CallFailure::Flagged(BackendErrorKind::Other))
            ),
            "an answer came, and no rule knows its text: {:?}",
            failed.failure
        );
        assert_eq!(
            failed.summary,
            "error: failed to get issue: 404 Not Found | more"
        );
        assert_eq!(paths(&failed), [METADATA_FILE, "content/1.txt"]);
    }

    #[test]
    fn a_failure_that_the_tool_reports_gets_the_kind_that_its_answer_gives() {
        let output = serde_json::from_value(json!({
            "content": [text("MCP error -32602: Tool no-such-tool not found")],
            "isError": true
        }))
        .unwrap();
        let failed = folder(json!({}), Ok(output));

        assert_eq!(
            failed.failure.as_ref().map(CallFailure::kind),
            Some(BackendErrorKind::Validation)
        );
    }

    #[test]
    fn a_text_block_that_holds_the_structured_result_is_kept_and_the_structured_copy_is_dropped() {
        let items = json!([{ "number": 1, "title": "a" }, { "number": 2, "title": "b" }]);
        for text_holds in [items.clone(), json!({ "result": items })] {
            let result = answered(json!({
                "content": [text(&text_holds.to_string())],
                "structuredContent": { "result": items }
            }));

            assert_eq!(
                paths(&result),
                [METADATA_FILE, "content/1.json"],
                "{text_holds}"
            );
            assert_eq!(metadata(&result)["structured"], Value::Null);
            assert!(
                result.summary.contains("2 × {number, title}"),
                "{}",
                result.summary
            );
        }
    }

    #[test]
    fn a_large_number_keeps_each_digit() {
        let body = r#"{"id": 1234567890123456789012345, "name": "a"}"#;
        let result = answered(json!({
            "content": [text(body)],
            "structuredContent": serde_json::from_str::<Value>(body).unwrap()
        }));

        assert_eq!(file(&result, "content/1.json"), body.as_bytes());
    }

    #[test]
    fn an_object_with_one_key_that_is_not_a_wrapper_stays_whole() {
        let result = answered(json!({
            "content": [text(r#"{"error": "AccessDenied"}"#)],
            "structuredContent": { "error": "AccessDenied" }
        }));

        assert_eq!(paths(&result), [METADATA_FILE, "content/1.json"]);
        assert_eq!(result.summary, "possible error: AccessDenied");
        let only_structured = answered(json!({
            "content": [],
            "structuredContent": { "error": "AccessDenied" }
        }));
        let structured: Value =
            serde_json::from_slice(file(&only_structured, STRUCTURED_FILE)).unwrap();
        assert_eq!(structured, json!({ "error": "AccessDenied" }));
    }

    #[test]
    fn a_summary_from_server_text_stays_on_one_short_line() {
        let name = format!("big\n{}", "x".repeat(400));
        let result = answered(json!({
            "content": [{ "type": "resource_link", "uri": "repo://x/y", "name": name }]
        }));

        assert!(!result.summary.contains('\n'), "{}", result.summary);
        assert!(result.summary.chars().count() <= summary::SUMMARY_CHARS + 1);
    }

    #[test]
    fn a_text_block_for_each_item_of_the_structured_list_is_dropped() {
        let result = answered(json!({
            "content": [text(r#"{"id": 1}"#), text(r#"{"id": 2}"#)],
            "structuredContent": { "result": [{ "id": 1 }, { "id": 2 }] }
        }));

        assert_eq!(paths(&result), [METADATA_FILE, STRUCTURED_FILE]);
    }

    #[test]
    fn structured_text_that_a_text_block_holds_is_dropped_and_the_text_is_kept() {
        let doc = "# Lambda\n\nRuns code without servers.";
        let result = answered(json!({
            "content": [text(doc)],
            "structuredContent": { "result": doc }
        }));

        assert_eq!(paths(&result), [METADATA_FILE, "content/1.md"]);
        assert_eq!(file(&result, "content/1.md"), doc.as_bytes());
        assert_eq!(metadata(&result)["structured"], Value::Null);
        assert_eq!(result.summary, "Runs code without servers.");
    }

    #[test]
    fn structured_content_that_copies_the_blocks_is_dropped() {
        let blocks = json!([{ "type": "image", "data": "iVBORw==", "mimeType": "image/png" }]);
        let result = answered(json!({
            "content": blocks,
            "structuredContent": { "content": blocks }
        }));

        assert_eq!(paths(&result), [METADATA_FILE, "content/1.png"]);
        assert_eq!(file(&result, "content/1.png"), [0x89, 0x50, 0x4e, 0x47]);
        assert_eq!(result.summary, "image/png, 4 B → content/1.png");
        let facts = &metadata(&result)["content"][0];
        assert!(facts.get("data").is_none(), "the bytes went to the file");
        assert_eq!(facts["mimeType"], "image/png");
        assert_eq!(facts["bytes"], 4);
    }

    #[test]
    fn json_text_is_kept_as_the_server_wrote_it_and_the_summary_shows_its_shape() {
        let body = r#"{"total_count":2,"items":[{"number":1,"title":"a"}]}"#;
        let result = answered(json!({ "content": [text(body)] }));

        assert_eq!(paths(&result), [METADATA_FILE, "content/1.json"]);
        assert_eq!(file(&result, "content/1.json"), body.as_bytes());
        assert_eq!(
            result.summary,
            "items: 1 × {number, title} | total_count: 2"
        );
    }

    #[test]
    fn a_shape_leaves_out_the_fields_that_are_null() {
        let result = answered(json!({
            "content": [text(r#"{"authorizationRequired": null, "items": [{"nodeId": "n1"}]}"#)]
        }));

        assert_eq!(result.summary, "items: 1 × {nodeId}");
    }

    #[test]
    fn json_blocks_of_one_shape_summarize_as_a_count() {
        let result = answered(json!({
            "content": [
                text(r#"{"url": "https://a", "title": "A"}"#),
                text(r#"{"url": "https://b", "title": "B"}"#)
            ]
        }));

        assert_eq!(result.summary, "2 blocks × {title, url}");
    }

    #[test]
    fn json_that_names_an_error_summarizes_as_a_possible_error_without_the_flag() {
        for (body, reason) in [
            (r#"{"error": "AccessDenied"}"#, "AccessDenied"),
            (r#"{"error": {"message": "no table"}}"#, "no table"),
            (
                r#"{"status": "error", "message": "bad query"}"#,
                "bad query",
            ),
        ] {
            let result = answered(json!({ "content": [text(body)] }));
            assert_eq!(
                result.summary,
                format!("possible error: {reason}"),
                "{body}"
            );
            assert!(!result.is_error(), "only the tool sets the flag: {body}");
        }
    }

    #[test]
    fn a_text_block_gets_the_extension_that_its_content_shows() {
        for (body, extension) in [
            ("diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b", "diff"),
            ("name,team\nalice,core\nbob,sync", "csv"),
            ("Results:\n- one\n- two", "md"),
            ("See [docs](https://x)", "md"),
            ("plain words, and one comma", "txt"),
        ] {
            assert_eq!(text_extension(body), extension, "{body}");
        }
    }

    #[test]
    fn a_text_summary_skips_headings_and_code_fences() {
        let result = answered(json!({
            "content": [text("# Search Results\n```\nfound 3 issues\n```")]
        }));

        assert_eq!(result.summary, "found 3 issues");
    }

    #[test]
    fn an_embedded_resource_is_named_from_its_uri_and_a_link_is_written_unfetched() {
        let result = answered(json!({
            "content": [
                text("successfully downloaded"),
                { "type": "resource", "resource": {
                    "uri": "repo://strands-agents/stash/contents/README.md?ref=main",
                    "mimeType": "text/markdown", "text": "# Stash" } },
                { "type": "resource", "resource": {
                    "uri": "repo://x/logo.png", "mimeType": "image/png", "blob": "iVBORw==" } },
                { "type": "resource_link", "uri": "repo://x/big.parquet",
                  "name": "big.parquet", "size": 4_194_304 }
            ]
        }));

        assert_eq!(
            paths(&result),
            [
                METADATA_FILE,
                "content/1.txt",
                "content/2__README.md",
                "content/3__logo.png",
                "content/4__big.parquet.link.json"
            ]
        );
        assert_eq!(file(&result, "content/2__README.md"), b"# Stash");
        assert_eq!(
            file(&result, "content/3__logo.png"),
            [0x89, 0x50, 0x4e, 0x47]
        );
        let link: Value =
            serde_json::from_slice(file(&result, "content/4__big.parquet.link.json")).unwrap();
        assert_eq!(link["fetched"], false);
        assert_eq!(link["uri"], "repo://x/big.parquet");
        let facts = &metadata(&result)["content"][1];
        assert_eq!(
            facts["resource"]["uri"],
            "repo://strands-agents/stash/contents/README.md?ref=main"
        );
        assert!(facts["resource"].get("text").is_none());
    }

    #[test]
    fn a_link_alone_summarizes_as_a_link_that_was_not_fetched() {
        let result = answered(json!({
            "content": [{ "type": "resource_link", "uri": "repo://x/big.parquet",
                          "name": "big.parquet", "size": 4_194_304 }]
        }));

        assert_eq!(
            result.summary,
            "resource link: big.parquet (4 MiB, not fetched) → content/1__big.parquet.link.json"
        );
    }

    #[test]
    fn data_that_is_not_base64_is_named_as_a_problem_and_kept_in_the_metadata() {
        let result = answered(json!({
            "content": [{ "type": "image", "data": "not base64!", "mimeType": "image/png" }]
        }));

        assert_eq!(paths(&result), [METADATA_FILE]);
        let facts = metadata(&result)["content"][0].clone();
        assert!(
            facts["problem"].as_str().unwrap().contains("not base64"),
            "{facts}"
        );
        assert_eq!(facts["data"], "not base64!", "the bytes are not lost");
    }

    #[test]
    fn base64_with_line_breaks_or_without_padding_is_decoded() {
        for data in ["iVBO\nRw==", "iVBORw", " iVBO Rw==\r\n"] {
            let result = answered(json!({
                "content": [{ "type": "image", "data": data, "mimeType": "image/png" }]
            }));
            assert_eq!(
                file(&result, "content/1.png"),
                [0x89, 0x50, 0x4e, 0x47],
                "{data:?}"
            );
        }
    }

    #[test]
    fn an_error_key_that_is_false_is_not_a_possible_error() {
        let result = answered(json!({
            "content": [text(r#"{"error": false, "items": [1]}"#)]
        }));

        assert_eq!(result.summary, "items: 1 × number");
    }

    #[test]
    fn the_metadata_keeps_the_envelope_and_the_facts_of_each_block() {
        let result = answered(json!({
            "content": [{ "type": "text", "text": "ok", "annotations": { "priority": 0.8 } },
                        { "type": "future-block", "payload": [1] }],
            "_meta": { "requestId": "req-1" }
        }));

        let metadata = metadata(&result);
        assert_eq!(metadata["envelope"]["_meta"]["requestId"], "req-1");
        assert_eq!(metadata["content"][0]["annotations"]["priority"], 0.8);
        assert_eq!(metadata["content"][1]["payload"], json!([1]));
        assert!(metadata["content"][1].get("file").is_none());
        assert_eq!(metadata["tool"], "search_issues");
        assert_eq!(metadata["is_error"], false);
    }

    #[test]
    fn an_answer_with_no_content_says_so() {
        assert_eq!(answered(json!({ "content": [] })).summary, "no content");
    }
}
