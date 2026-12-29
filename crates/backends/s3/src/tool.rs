//! The `get_object` tool: an agent fetches one object by the path of its file,
//! and the object becomes the same file, and the same record, that a listing
//! makes.

use serde_json::{Map, Value, json};
use stash_backend::{
    BackendError, InvokeResult, Presentation, ProjectedRecord, RecordRole, Result, ToolDescriptor,
};

use crate::object::S3Object;

pub(crate) const GET_OBJECT: &str = "get_object";

/// The descriptor of `get_object`, read-only, so a hydration plan may call it.
pub(crate) fn get_object() -> ToolDescriptor {
    let mut extra = Map::new();
    extra.insert("annotations".into(), json!({ "readOnlyHint": true }));
    ToolDescriptor {
        name: GET_OBJECT.into(),
        description: Some(
            "Fetch one object of the bucket by the path of its file below this source's folder, and write it to that file. Use it for an object that is not in the folder yet, or to fetch one again.".into()
        ),
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "The path of the object's file below this source's folder, such as `runbooks/deploy.md`."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        output_schema: None,
        extra,
    }
}

/// The path of a call of `get_object`.
pub(crate) fn path_of(input: &Value) -> Result<&str> {
    input
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| BackendError::validation().with_code("get_object takes a string `path`"))
}

/// The answer of `get_object`: the object as the same record that a listing
/// makes, at the path of its key. It prints as its path and its preview: its
/// bytes can be an image or a large text.
pub(crate) fn result(object: S3Object) -> InvokeResult {
    let summary = format!("fetched {}", object.key);
    InvokeResult {
        records: vec![ProjectedRecord {
            projection: Box::new(object),
            presentation: Presentation::Preview,
            role: RecordRole::Content,
        }],
        summary: Some(summary),
        failure: None,
    }
}
