//! One object of the bucket as a file of the mount.

use serde::Serialize;
use stash_backend::{
    BackendDirPath, BackendFilePath, Body, FileName, FileProjection, Result, Templates, Timestamp,
};

/// The most characters of a text object that its preview shows.
const HEAD_CHARS: usize = 300;

/// The file of an object is its bytes ([`Body::Raw`]), so only the preview
/// renders.
static OBJECT: Templates = Templates::preview_only(include_str!("../templates/object.preview.j2"));

/// One object, at the path of its key below the source's prefix.
#[derive(Serialize)]
pub struct S3Object {
    /// The whole key, also the prefix. It is the record's id.
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) content_type: Option<String>,
    /// The start of a text object, for its preview. `None` for an object that
    /// is not text.
    pub(crate) head: Option<String>,
    #[serde(skip)]
    pub(crate) modified: Option<Timestamp>,
    #[serde(skip)]
    pub(crate) path: BackendFilePath,
    #[serde(skip)]
    pub(crate) bytes: Vec<u8>,
    /// The `stash_key` of an object that is the copy of a note, from its
    /// metadata.
    #[serde(skip)]
    pub(crate) note_key: Option<String>,
}

impl S3Object {
    pub(crate) fn new(key: String, path: BackendFilePath, bytes: Vec<u8>) -> Self {
        let head = std::str::from_utf8(&bytes)
            .ok()
            .map(|text| text.chars().take(HEAD_CHARS).collect());
        S3Object {
            key,
            size: bytes.len() as u64,
            content_type: None,
            head,
            modified: None,
            path,
            bytes,
            note_key: None,
        }
    }
}

impl FileProjection for S3Object {
    fn templates(&self) -> &'static Templates {
        &OBJECT
    }

    fn id(&self) -> &str {
        &self.key
    }

    fn file_name(&self) -> Result<FileName> {
        Ok(self.path.file_name().clone())
    }

    fn dir(&self) -> &BackendDirPath {
        self.path.parent()
    }

    fn updated_at(&self) -> Option<Timestamp> {
        self.modified
    }

    fn note_key(&self) -> Option<&str> {
        self.note_key.as_deref()
    }

    fn body(&self) -> Body<'_> {
        Body::Raw(&self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(bytes: &[u8]) -> S3Object {
        let path = BackendFilePath::parse("runbooks/deploy.md").unwrap();
        let mut object = S3Object::new("docs/runbooks/deploy.md".into(), path, bytes.to_vec());
        object.content_type = Some("text/markdown".into());
        object
    }

    #[test]
    fn an_object_is_its_bytes_at_its_key_and_its_preview_starts_with_its_text() {
        let file = stash_backend::testing::render(&object(b"# Deploy\nSteps")).unwrap();

        assert_eq!(file.path.to_string(), "runbooks/deploy.md");
        assert_eq!(&file.content.unwrap().bytes[..], b"# Deploy\nSteps");
        let preview = file.preview.unwrap();
        assert!(
            preview.starts_with("docs/runbooks/deploy.md · text/markdown · 14 bytes\n# Deploy"),
            "the text starts on its own line: {preview}"
        );
    }

    #[test]
    fn an_object_that_is_not_text_has_no_text_in_its_preview() {
        let file = stash_backend::testing::render(&object(&[0x89, b'P', 0xff])).unwrap();

        assert_eq!(&file.content.unwrap().bytes[..], &[0x89, b'P', 0xff]);
        assert_eq!(
            file.preview.unwrap().trim_end(),
            "docs/runbooks/deploy.md · text/markdown · 3 bytes"
        );
    }
}
