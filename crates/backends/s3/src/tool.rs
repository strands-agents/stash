//! The `get_object` tool: an agent fetches one object by the path of its file,
//! and the object becomes the same file, and the same record, that a listing
//! makes.

use serde_json::{Map, Value, json};
use stash_backend::{
    BackendError, InvokeResult, Presentation, ProjectedRecord, RecordRole, Result, ToolDescriptor,
};

use crate::listing::Listing;
use crate::object::S3Object;

pub(crate) const GET_OBJECT: &str = "get_object";
pub(crate) const LIST_OBJECTS: &str = "list_objects";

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

/// The descriptor of `list_objects`, read-only, so a hydration plan may call
/// it too.
pub(crate) fn list_objects() -> ToolDescriptor {
    let mut extra = Map::new();
    extra.insert("annotations".into(), json!({ "readOnlyHint": true }));
    ToolDescriptor {
        name: LIST_OBJECTS.into(),
        description: Some(
            "List the folders and the objects in one folder of this source, with the size and the date of each object, and download none. Use it to find the path of an object for get_object. Each page is a snapshot of when it was listed: call it again for the folder as it is now.".into()
        ),
        input_schema: json!({
            "type": "object",
            "properties": {
                "folder": {
                    "type": "string",
                    "description": "A folder of this source, as its path below the source's folder, which ends with `/`, such as `runbooks/`. With none, the top of the source."
                },
                "cursor": {
                    "type": "string",
                    "description": "The cursor of the next page, from the last page."
                }
            },
            "additionalProperties": false
        }),
        output_schema: None,
        extra,
    }
}

/// The folder and the cursor of a call of `list_objects`: an absent folder,
/// or `/`, is the top of the source. Input with another field, such as
/// `path`, is refused: both fields are optional, so a misnamed one would
/// list the top of the source in place of the folder that it names.
pub(crate) fn folder_of(input: &Value) -> Result<(&str, Option<&str>)> {
    let Some(fields) = input.as_object() else {
        return Err(BackendError::validation().with_code("list_objects takes an object"));
    };
    if let Some(other) = fields
        .keys()
        .find(|name| !matches!(name.as_str(), "folder" | "cursor"))
    {
        return Err(BackendError::validation().with_code(format!(
            "list_objects takes only `folder` and `cursor`, not `{other}`"
        )));
    }
    let folder = match string_of(input, "folder")? {
        None | Some("/") => "",
        Some(folder) => {
            crate::config::folder("folder", folder)
                .map_err(|reason| BackendError::validation().with_code(reason))?;
            folder
        }
    };
    Ok((folder, string_of(input, "cursor")?))
}

/// The string `name` of `input`: `None` when it is absent, and an error when
/// it is not a string.
fn string_of<'a>(input: &'a Value, name: &str) -> Result<Option<&'a str>> {
    match input.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => {
            Err(BackendError::validation()
                .with_code(format!("list_objects takes a string `{name}`")))
        }
    }
}

/// The answer of `list_objects`: the page of the listing, a snapshot that
/// prints whole, and a line of its counts.
pub(crate) fn listed(listing: Listing) -> InvokeResult {
    let summary = format!(
        "{} objects and {} folders in {}",
        listing.objects.len(),
        listing.folders.len(),
        if listing.folder.is_empty() {
            "the top of the source"
        } else {
            &listing.folder
        }
    );
    InvokeResult {
        records: vec![ProjectedRecord {
            projection: Box::new(listing),
            presentation: Presentation::Inline,
            role: RecordRole::Content,
        }],
        summary: Some(summary),
        failure: None,
    }
}
