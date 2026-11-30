//! The one-line summary of a tool call's result: the failure, the shape of
//! the JSON, or the first lines of the text.

use serde_json::Value;

use crate::error::clip_to;
use crate::render;

pub(crate) const SUMMARY_CHARS: usize = 150;

/// How a summary starts when JSON says that the call failed, and the tool did
/// not flag it.
pub(crate) const POSSIBLE_ERROR: &str = "possible error:";

/// What the files of a result hold, for its summary.
#[derive(Default)]
pub(crate) struct Facts {
    /// The JSON that the summary shows the shape of: `structuredContent`, or
    /// else each text block that is JSON.
    pub(crate) json: Vec<Value>,
    /// The first text block that is not JSON.
    pub(crate) text: Option<String>,
    /// The first block that is binary, embedded, or a link: its line in the
    /// summary.
    pub(crate) other: Option<String>,
}

/// The summary of an answer: the failure that JSON names, as `error:` when
/// the tool flagged it and as `possible error:` when it did not; else what the
/// answer holds.
pub(crate) fn of(facts: &Facts, is_error: bool) -> String {
    let reason = facts.json.iter().find_map(error_in);
    let line = match (is_error, reason) {
        (true, Some(reason)) => format!("error: {reason}"),
        (true, None) => format!(
            "error: {}",
            summary(facts).unwrap_or_else(|| "the tool reported an error".into())
        ),
        (false, Some(reason)) => format!("{POSSIBLE_ERROR} {reason}"),
        (false, None) => summary(facts).unwrap_or_else(|| "no content".into()),
    };
    cut(&line)
}

pub(crate) fn unanswered(reason: &str) -> String {
    cut(&format!("error: {reason}"))
}

/// What the answer holds, in this order: the shape of the JSON; the first
/// lines of the text; the first binary, embedded, or linked block.
fn summary(facts: &Facts) -> Option<String> {
    if let [one] = facts.json.as_slice() {
        return Some(shape(one));
    }
    if let Some(first) = facts.json.first() {
        let keys = keys_of(first);
        if !keys.is_empty() && facts.json.iter().all(|value| keys_of(value) == keys) {
            return Some(format!("{} blocks × {keys}", facts.json.len()));
        }
        return Some(shape(first));
    }
    if let Some(text) = &facts.text {
        return Some(text_summary(text));
    }
    facts.other.clone()
}

/// The failure that JSON names, when its top level has an `error` key or a
/// `status` of `"error"`. Many servers report a failure as a success.
fn error_in(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    if let Some(error) = map
        .get("error")
        .filter(|error| !error.is_null() && **error != Value::Bool(false))
    {
        return Some(match error {
            Value::String(text) => text.clone(),
            Value::Object(fields) => fields
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| error.to_string(), str::to_string),
            other => other.to_string(),
        });
    }
    (map.get("status").and_then(Value::as_str) == Some("error")).then(|| {
        map.get("message")
            .and_then(Value::as_str)
            .unwrap_or("status: error")
            .to_string()
    })
}

/// The shape of a JSON value: `items: 30 × {number, title} | total_count: 1234`.
/// A field that is `null` says nothing, and `"error": false` would read as a
/// failure, so both are left out.
fn shape(value: &Value) -> String {
    match value {
        Value::Array(items) => count_of(items),
        Value::Object(map) => map
            .iter()
            .filter(|(key, value)| !value.is_null() && !(*key == "error" && **value == false))
            .map(|(key, value)| match value {
                Value::Array(items) => format!("{key}: {}", count_of(items)),
                Value::Object(_) => format!("{key}: {}", keys_of(value)),
                scalar => format!("{key}: {}", clip_to(&scalar.to_string(), 40)),
            })
            .collect::<Vec<_>>()
            .join(" | "),
        scalar => scalar.to_string(),
    }
}

/// `30 × {number, title}`, or `3 × string` for items that are not objects.
fn count_of(items: &[Value]) -> String {
    let kind = match items.first() {
        Some(first @ Value::Object(_)) => keys_of(first),
        Some(Value::String(_)) => "string".into(),
        Some(Value::Number(_)) => "number".into(),
        Some(Value::Bool(_)) => "boolean".into(),
        Some(Value::Array(_)) => "array".into(),
        Some(Value::Null) | None => "null".into(),
    };
    format!("{} × {kind}", items.len())
}

/// `{a, b, c}`: the keys of an object, at most five of them.
fn keys_of(value: &Value) -> String {
    let Some(map) = value.as_object() else {
        return String::new();
    };
    let mut keys: Vec<&str> = map.keys().map(String::as_str).take(5).collect();
    if map.len() > 5 {
        keys.push("…");
    }
    format!("{{{}}}", keys.join(", "))
}

/// The first lines of a text, after the lines that say little: headings, code
/// fences, and blank lines.
fn text_summary(text: &str) -> String {
    let telling: Vec<&str> = text
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            !line.starts_with('#') && !line.starts_with("```")
        })
        .collect();
    let shown = render::preview(telling.join("\n").as_bytes());
    if shown.is_empty() {
        render::preview(text.as_bytes())
    } else {
        shown
    }
}

fn cut(text: &str) -> String {
    clip_to(text, SUMMARY_CHARS)
}
