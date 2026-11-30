use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
use stash_path::{BackendFilePath, NamespaceScope};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::file_projection::FileProjection;

pub type BackendId = Arc<str>;

/// One object a backend serves, described in the backend's own terms.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BackendEntry {
    /// The native id, to pass back to [`get`](crate::AnySource::get).
    pub id: BackendId,

    /// The complete file path relative to this backend's mount root.
    pub path: BackendFilePath,

    /// A backend-owned fallback for a collision at [`Self::path`].
    ///
    /// Most backends leave this absent because their native paths are already
    /// unique. A kind that names its files by title gets one from
    /// `render::entry`: the name with `__` and a hash of the native id.
    pub disambiguated_path: Option<BackendFilePath>,

    /// The bytes that the listing or the search returned inline, when it did.
    pub content: Option<Content>,
    /// What a search result shows of the entry, as its preview template makes
    /// it, when the entry has its content.
    pub preview: Option<String>,

    pub created_at: Option<SystemTime>,
    pub updated_at: Option<SystemTime>,

    /// The `stash_key` of a record that is a copy of a Stash note.
    pub key: Option<Arc<str>>,
}

impl BackendEntry {
    pub fn new(id: impl Into<BackendId>, path: BackendFilePath) -> Self {
        BackendEntry {
            id: id.into(),
            path,
            disambiguated_path: None,
            content: None,
            preview: None,
            created_at: None,
            updated_at: None,
            key: None,
        }
    }

    pub fn with_disambiguated_path(mut self, path: BackendFilePath) -> Self {
        self.disambiguated_path = Some(path);
        self
    }

    /// Bytes that the listing or the search returned inline.
    pub fn with_content(mut self, content: Content) -> Self {
        self.content = Some(content);
        self
    }
}

/// A fetched object's bytes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Content {
    pub bytes: Arc<[u8]>,
}

impl Content {
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        Content {
            bytes: bytes.into(),
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl<T: Into<Arc<[u8]>>> From<T> for Content {
    fn from(bytes: T) -> Self {
        Content::new(bytes)
    }
}

/// One search result. The rank is its place in the results. The score goes
/// only to the `stash search` output, because two stores' scores do not
/// compare.
#[derive(Clone, PartialEq, Debug)]
pub struct Scored<T> {
    pub item: T,
    /// The store's relevance score, when it gives one.
    pub score: Option<f64>,
}

impl<T> From<T> for Scored<T> {
    fn from(item: T) -> Self {
        Scored { item, score: None }
    }
}

impl<R: FileProjection + 'static> Scored<R> {
    /// The result, with its record as a `Box<dyn FileProjection>`.
    pub fn boxed(self) -> Scored<Box<dyn FileProjection>> {
        Scored {
            item: Box::new(self.item),
            score: self.score,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Cursor(Arc<str>);

impl Serialize for Cursor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Cursor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Cursor::new)
    }
}

impl Cursor {
    pub fn new(token: impl Into<Arc<str>>) -> Self {
        Cursor(token.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One page of a listing. In `HydrationPlan::listings`, it is the whole
/// listing, which the router asks for page by page. Its serde form is the
/// `list` request of the plugin protocol.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ListRequest {
    /// Where to resume, or `None` to start from the beginning.
    pub cursor: Option<Cursor>,
    /// Max entries in this page, or `None` to take the backend's natural page.
    /// In `HydrationPlan::listings`, the most records of all the pages.
    pub limit: Option<NonZeroUsize>,
    /// Which part of the backend to list. [`NamespaceScope::All`] is everything
    /// the backend serves; a backend that can only address one namespace at a
    /// time is listed once per configured scope.
    #[serde(skip_serializing_if = "is_all")]
    pub scope: NamespaceScope,
    /// Metadata predicates the backend applies server-side before returning a
    /// page. Empty means an unfiltered listing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<MetadataFilter>,
}

fn is_all(scope: &NamespaceScope) -> bool {
    *scope == NamespaceScope::All
}

/// One metadata predicate a backend evaluates server-side, on both the list and
/// the search path.
///
/// Backend-neutral: a backend renders it in its own request shape, but callers
/// (hydration, search) speak only in these. Generic over key/op/value so any
/// predicate the backend accepts crosses unchanged; a higher layer decides which
/// keys and operators it exposes to configuration.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MetadataFilter {
    /// The metadata key, e.g. a backend's system-generated creation-time key or
    /// a declared indexed key.
    pub key: String,
    pub op: FilterOp,
    pub value: FilterValue,
}

/// The comparison a [`MetadataFilter`] applies. A closed set; each backend maps
/// these to its own operator vocabulary.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, JsonSchema)]
pub enum FilterOp {
    /// After it.
    #[serde(rename = "gt")]
    GreaterThan,
    /// At or after it.
    #[serde(rename = "gte")]
    GreaterThanOrEquals,
    /// Before it.
    #[serde(rename = "lt")]
    LessThan,
    /// At or before it.
    #[serde(rename = "lte")]
    LessThanOrEquals,
    /// Exactly at it.
    #[serde(rename = "eq")]
    Equals,
}

/// A [`MetadataFilter`]'s right-hand value.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FilterValue {
    /// A timestamp in whole Unix seconds.
    DateTime(i64),
    /// A numeric value, held as bits so the type stays `Eq`; build with
    /// [`FilterValue::number`].
    Number(u64),
    /// A string value.
    Text(String),
}

impl FilterValue {
    pub fn number(value: f64) -> Self {
        FilterValue::Number(value.to_bits())
    }
}

/// The serde form of a [`FilterValue`]: a time is RFC 3339, as each other time
/// of the plugin protocol, and a number is the number, not its bits.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FilterValueForm {
    Datetime(String),
    Number(f64),
    Text(String),
}

impl Serialize for FilterValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let form = match self {
            FilterValue::DateTime(secs) => FilterValueForm::Datetime(
                OffsetDateTime::from_unix_timestamp(*secs)
                    .ok()
                    .and_then(|at| at.format(&Rfc3339).ok())
                    .ok_or_else(|| {
                        ser::Error::custom(format!("the time {secs} is out of range"))
                    })?,
            ),
            FilterValue::Number(bits) => FilterValueForm::Number(f64::from_bits(*bits)),
            FilterValue::Text(text) => FilterValueForm::Text(text.clone()),
        };
        form.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FilterValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match FilterValueForm::deserialize(deserializer)? {
            FilterValueForm::Datetime(text) => {
                let at = OffsetDateTime::parse(&text, &Rfc3339).map_err(|error| {
                    de::Error::custom(format!("the time {text:?} is not RFC 3339: {error}"))
                })?;
                FilterValue::DateTime(at.unix_timestamp())
            }
            FilterValueForm::Number(number) => FilterValue::number(number),
            FilterValueForm::Text(text) => FilterValue::Text(text),
        })
    }
}

impl ListRequest {
    pub fn new() -> Self {
        ListRequest::default()
    }

    /// List one namespace of the backend.
    pub fn in_scope(scope: NamespaceScope) -> Self {
        ListRequest {
            cursor: None,
            limit: None,
            scope,
            filters: Vec::new(),
        }
    }

    pub fn with_limit(mut self, limit: NonZeroUsize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Apply metadata predicates to this listing.
    pub fn with_filters(mut self, filters: Vec<MetadataFilter>) -> Self {
        self.filters = filters;
        self
    }

    /// The next page of this same listing.
    ///
    /// Takes `self` so the scope and limit carry over: a resumed request that
    /// silently widened back to [`NamespaceScope::All`] would list the whole
    /// backend from page two onward.
    pub fn resume_at(mut self, cursor: Cursor) -> Self {
        self.cursor = Some(cursor);
        self
    }
}

/// One search of one source. Its serde form is the `search` request of the
/// plugin protocol.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    /// The part of the source to search. A source that cannot search below its
    /// root refuses any other scope with `Unsupported`.
    #[serde(default, skip_serializing_if = "is_all")]
    pub scope: NamespaceScope,
    pub limit: NonZeroUsize,
    /// Metadata predicates that the source applies with the query. Empty means
    /// the query alone decides what comes back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<MetadataFilter>,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>, scope: NamespaceScope, limit: NonZeroUsize) -> Self {
        SearchRequest {
            query: query.into(),
            scope,
            limit,
            filters: Vec::new(),
        }
    }

    pub fn with_filters(mut self, filters: Vec<MetadataFilter>) -> Self {
        self.filters = filters;
        self
    }
}

/// One page of a listing. Only `next: None` ends the listing.
#[derive(Clone, PartialEq, Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<Cursor>,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Page::last(Vec::new())
    }
}

impl<T> Page<T> {
    pub fn last(items: Vec<T>) -> Self {
        Page { items, next: None }
    }

    pub fn with_next(mut self, cursor: Cursor) -> Self {
        self.next = Some(cursor);
        self
    }
}

impl<R: FileProjection + 'static> Page<R> {
    /// The page, with each record as a `Box<dyn FileProjection>`.
    pub fn boxed(self) -> Page<Box<dyn FileProjection>> {
        Page {
            items: self
                .items
                .into_iter()
                .map(|record| Box::new(record) as Box<dyn FileProjection>)
                .collect(),
            next: self.next,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_path::{BackendDirPath, BackendScope, NamespaceScope};

    #[test]
    fn an_empty_object_is_not_an_absent_one() {
        // `fetch` returning empty bytes means the object is empty; absence is an
        // `Err(NotFound)`. The Router relies on the distinction to avoid
        // refetching a zero-byte record forever.
        let empty = Content::new(&[][..]);
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn content_is_constructible_from_the_usual_byte_sources() {
        assert_eq!(&*Content::new(&b"slice"[..]).bytes, b"slice");
        assert_eq!(&*Content::new(b"vec".to_vec()).bytes, b"vec");
        let via_into: Content = b"into".to_vec().into();
        assert_eq!(&*via_into.bytes, b"into");
    }

    #[test]
    fn an_entry_always_has_a_file_path() {
        let path = BackendFilePath::parse("actor/alice/notes.md").unwrap();
        let e = BackendEntry::new("mem-1", path.clone());
        assert_eq!(e.path, path);
        assert_eq!(e.disambiguated_path, None);
        assert_eq!(e.content, None);
    }

    #[test]
    fn a_projection_backend_can_supply_a_collision_fallback() {
        let primary = BackendFilePath::parse("facts/readable.md").unwrap();
        let fallback = BackendFilePath::parse("facts/readable__record-1.md").unwrap();
        let entry =
            BackendEntry::new("record-1", primary).with_disambiguated_path(fallback.clone());
        assert_eq!(entry.disambiguated_path, Some(fallback));
    }

    // --- NamespaceScope ---

    /// The group of an object sitting in namespace `s`.
    fn g(s: &str) -> BackendDirPath {
        BackendDirPath::parse(s).expect("valid test path")
    }

    #[test]
    fn scope_all_covers_everything() {
        for ns in ["", "actor/alice", "deep/er/still"] {
            assert!(NamespaceScope::All.contains(&g(ns)), "{ns:?}");
        }
    }

    #[test]
    fn an_exact_scope_stops_at_its_own_namespace() {
        // The distinction the old `recursive: bool` had but no implementation
        // honored: `Exact` must exclude objects in *sub*namespaces.
        let scope = NamespaceScope::Exact(g("actor/alice"));
        assert!(
            scope.contains(&g("actor/alice")),
            "an object in the namespace"
        );
        assert!(
            !scope.contains(&g("actor/alice/facts")),
            "an object one level deeper is outside an exact scope"
        );
        assert!(!scope.contains(&g("actor/bob")), "a sibling namespace");
        assert!(!scope.contains(&g("actor")), "the parent namespace");
        assert!(!scope.contains(&g("")), "a root-level object");
    }

    #[test]
    fn a_subtree_scope_reaches_all_the_way_down() {
        let scope = NamespaceScope::Subtree(g("actor/alice"));
        assert!(
            scope.contains(&g("actor/alice")),
            "inclusive of its own root"
        );
        assert!(scope.contains(&g("actor/alice/facts")));
        assert!(scope.contains(&g("actor/alice/facts/deep/er")));
        assert!(!scope.contains(&g("actor/bob")));
        assert!(!scope.contains(&g("actor")), "not upward");
    }

    #[test]
    fn scope_matching_is_name_wise_not_textual() {
        // `actor/ali` must not capture `actor/alice`, which a string-prefix test
        // would.
        assert!(!NamespaceScope::Exact(g("actor/ali")).contains(&g("actor/alice")));
        assert!(!NamespaceScope::Subtree(g("actor/ali")).contains(&g("actor/alice")));
    }

    #[test]
    fn the_default_scope_is_the_whole_backend() {
        // So a caller that omits a scope searches everything rather than nothing.
        assert_eq!(BackendScope::default(), BackendScope::All);
        assert_eq!(BackendScope::All.path(), None);
        assert_eq!(NamespaceScope::Exact(g("a/b")).path(), Some(&g("a/b")));
    }

    // --- Listing ---

    #[test]
    fn an_empty_page_is_not_the_end_of_a_listing() {
        // Only a `None` continuation terminates: a backend may filter a page
        // down to nothing and still have successors, so a caller keying off
        // `items.is_empty()` would stop early.
        let paused = Page::<BackendEntry>::default().with_next(Cursor::new("2"));
        assert!(paused.items.is_empty());
        assert!(paused.next.is_some());

        assert_eq!(Page::<BackendEntry>::last(Vec::new()).next, None);
    }

    #[test]
    fn a_resumed_request_carries_the_cursor_verbatim() {
        // The cursor is the backend's own token; a caller must not reinterpret it.
        let cursor = Cursor::new("opaque::token/=+");
        let req = ListRequest::new().resume_at(cursor.clone());
        assert_eq!(
            req.cursor.as_ref().map(Cursor::as_str),
            Some(cursor.as_str())
        );
    }

    #[test]
    fn a_fresh_request_takes_the_backends_natural_page() {
        let req = ListRequest::new();
        assert_eq!(req.cursor, None);
        assert_eq!(req.limit, None, "no limit means the backend chooses");
        assert_eq!(req.scope, NamespaceScope::All, "and everything it serves");

        let capped = ListRequest::new().with_limit(NonZeroUsize::new(50).unwrap());
        assert_eq!(capped.limit, NonZeroUsize::new(50));
    }

    #[test]
    fn resuming_keeps_the_scope_and_limit_of_the_listing() {
        // A second page that widened back to the whole backend would list
        // namespaces the caller never asked for.
        let scope = NamespaceScope::Subtree(BackendDirPath::parse("actor/alice").unwrap());
        let first = ListRequest::in_scope(scope.clone()).with_limit(NonZeroUsize::new(20).unwrap());
        let next = first.clone().resume_at(Cursor::new("page-2"));

        assert_eq!(next.scope, scope);
        assert_eq!(next.limit, first.limit);
        assert_eq!(next.cursor, Some(Cursor::new("page-2")));
    }
}
