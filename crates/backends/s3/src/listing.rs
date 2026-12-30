//! One page of a listing of a folder, as the file of a `list_objects` call:
//! its folders and its objects, with no object downloaded.

use serde::Serialize;
use stash_backend::{
    BackendDirPath, BackendFilePath, FileName, FileProjection, RecordLifecycle, Result, Templates,
    Timestamp,
};

/// The folder below the source that holds the listing pages.
const LISTINGS: &str = "_listings";

/// The name of the first page of a folder, in the folder of its path below
/// `_listings/`. A later page `N` is `_folder-N.md`.
const PAGE_NAME: &str = "_folder.md";

static LISTING: Templates = Templates::new(
    include_str!("../templates/listing.md.j2"),
    include_str!("../templates/listing.preview.j2"),
);

/// One object of a listing.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Listed {
    /// Its path below the source's folder: its key without the prefix.
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) modified: Option<Timestamp>,
    /// It is over `max_object_bytes`, so `get_object` does not download it.
    pub(crate) over_limit: bool,
}

/// One page of the listing of `folder`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Listing {
    /// The path of the folder below the source's folder, which ends with
    /// `/`; empty for the top of the source.
    pub(crate) folder: String,
    /// The path of each folder in it, for a later listing.
    pub(crate) folders: Vec<String>,
    pub(crate) objects: Vec<Listed>,
    /// The number of this page, from 1.
    pub(crate) page: usize,
    /// The cursor of the next page, `<page>:<token of S3>`.
    pub(crate) next: Option<String>,
    /// The id of the page: the whole key prefix of its folder and the page
    /// number.
    #[serde(skip)]
    pub(crate) id: String,
    /// The file of the page, from [`Listing::path_of`].
    #[serde(skip)]
    pub(crate) path: BackendFilePath,
}

impl Listing {
    /// The path of page `page` of `folder`: `_listings/<folder>/_folder.md`,
    /// and `_folder-<page>.md` for a later page, so each page of a listing
    /// keeps its own file. A folder with no local path, such as one with a
    /// name over 255 bytes, is `Validation`: the folder is the caller's.
    pub(crate) fn path_of(folder: &str, page: usize) -> Result<BackendFilePath> {
        let dir = format!("{LISTINGS}/{folder}");
        // Only the one `/` that ends a folder goes, so `a//` stays a folder
        // with an empty name, which is no path.
        let dir =
            BackendDirPath::parse(dir.strip_suffix('/').unwrap_or(&dir)).map_err(|error| {
                stash_backend::BackendError::validation()
                    .with_code(format!("the folder {folder:?}: {error}"))
            })?;
        let name = match page {
            1 => PAGE_NAME.to_string(),
            page => format!("_folder-{page}.md"),
        };
        let name = FileName::new(name).map_err(|error| {
            stash_backend::BackendError::validation().with_code(error.to_string())
        })?;
        Ok(dir.file(name))
    }

    /// The page number and the token of S3 of `cursor`, as a page names its
    /// next page: `<page>:<token>`, with a page from 2 to `u32::MAX`, so that
    /// the number of the page after it does not overflow.
    pub(crate) fn cursor_of(cursor: &str) -> Option<(usize, &str)> {
        let (page, token) = cursor.split_once(':')?;
        let page: usize =
            (page.parse().ok()).filter(|page| (2..=u32::MAX as usize).contains(page))?;
        (!token.is_empty()).then_some((page, token))
    }
}

impl FileProjection for Listing {
    fn templates(&self) -> &'static Templates {
        &LISTING
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn file_name(&self) -> Result<FileName> {
        Ok(self.path.file_name().clone())
    }

    fn dir(&self) -> &BackendDirPath {
        self.path.parent()
    }

    /// A page is true of the moment of its listing: a refresh of the first
    /// page alone would not match the later ones.
    fn lifecycle(&self) -> RecordLifecycle {
        RecordLifecycle::Snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_lists_each_folder_and_each_object_with_its_size() {
        let listing = Listing {
            folder: "runbooks/".into(),
            folders: vec!["runbooks/legacy/".into()],
            objects: vec![
                Listed {
                    path: "runbooks/Deploy.md".into(),
                    size: 12,
                    modified: None,
                    over_limit: false,
                },
                Listed {
                    path: "runbooks/dump.tar".into(),
                    size: 999,
                    modified: None,
                    over_limit: true,
                },
            ],
            page: 1,
            next: Some("2:page-2".into()),
            id: "docs/runbooks/#1".into(),
            path: Listing::path_of("runbooks/", 1).unwrap(),
        };
        let file = stash_backend::testing::render(&listing).unwrap();

        assert_eq!(file.path.to_string(), "_listings/runbooks/_folder.md");
        let page = String::from_utf8(file.content.unwrap().bytes.to_vec()).unwrap();
        assert!(page.starts_with("# runbooks/\n"), "{page}");
        assert!(page.contains("- `runbooks/legacy/`"), "{page}");
        assert!(
            page.contains("- `runbooks/Deploy.md` · 12 bytes\n"),
            "{page}"
        );
        assert!(
            page.contains("`runbooks/dump.tar` · 999 bytes · over max_object_bytes"),
            "{page}"
        );
        assert!(page.contains("\"cursor\": \"2:page-2\""), "{page}");
        assert!(
            page.find("\"cursor\"") < page.find("Folders, for list_objects"),
            "the cursor comes before the entries, so a page cut to its head keeps it: {page}"
        );
        assert!(page.contains("Listed at "), "{page}");
        assert_eq!(
            file.preview.as_deref(),
            Some("runbooks/: 2 objects, 1 folders")
        );
    }

    #[test]
    fn each_page_of_a_listing_has_its_own_file() {
        assert_eq!(
            Listing::path_of("", 1).unwrap().to_string(),
            "_listings/_folder.md"
        );
        assert_eq!(
            Listing::path_of("many/", 2).unwrap().to_string(),
            "_listings/many/_folder-2.md"
        );
    }

    #[test]
    fn a_folder_with_no_local_path_has_no_page() {
        assert!(Listing::path_of("a//", 1).is_err(), "an empty name");
        assert!(
            Listing::path_of(&format!("{}/", "a".repeat(300)), 1).is_err(),
            "a name over 255 bytes"
        );
        assert!(Listing::path_of("runbooks/legacy/", 1).is_ok());
    }

    #[test]
    fn a_cursor_names_its_page_and_the_token_of_s3() {
        assert_eq!(Listing::cursor_of("2:abc/def=="), Some((2, "abc/def==")));
        assert_eq!(Listing::cursor_of("abc"), None, "no page");
        assert_eq!(
            Listing::cursor_of("1:abc"),
            None,
            "the first page has no cursor"
        );
        assert_eq!(Listing::cursor_of("2:"), None, "no token");
        assert_eq!(
            Listing::cursor_of(&format!("{}:abc", usize::MAX)),
            None,
            "a page whose next one would overflow"
        );
    }
}
