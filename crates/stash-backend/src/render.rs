//! How a record becomes a file: the kind's name for it, its body, and its
//! preview from the kind's templates. When two names collide, the second
//! record gets `__<id fragment>` before the extension: hex of a hash of its id.

use std::sync::Arc;

use minijinja::syntax::SyntaxConfig;
use minijinja::value::Serde;
use minijinja::{AutoEscape, Environment, ErrorKind, UndefinedBehavior, Value, context};
use sha2::{Digest, Sha256};
use stash_path::{BackendDirPath, FileName, MAX_NAME_BYTES, PathError};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::error::{BackendError, Result};
use crate::excerpt::{QueryTerms, excerpt};
use crate::file_projection::{Body, FileProjection, Templates, Timestamp};
use crate::types::{BackendEntry, Content};

/// The extension of a dated name.
const EXTENSION: &str = "md";

/// The slug for text that holds nothing a file name can use.
const UNTITLED: &str = "untitled";

/// The date part of the name of a record with no date.
const UNDATED: &str = "undated";

/// The longest slug, in codepoints of the title.
const SLUG_CODEPOINTS: usize = 64;

/// How many bytes of the sha256 of an id its collision fragment holds, as hex.
/// 64 bits, because 8 hex characters collide in a large group of untitled
/// records, and the full hash makes each name 48 characters longer.
const ID_FRAGMENT_BYTES: usize = 8;

const PREVIEW_MAX_LINES: usize = 3;
const PREVIEW_MAX_CHARS: usize = 150;

/// `<date>__<slug>.md`: the day of `date`, or `undated`, and a slug of
/// `title`, or `untitled`.
pub fn dated_name(date: Option<Timestamp>, title: &str) -> Result<FileName> {
    let slug = slugify(title, SLUG_CODEPOINTS);
    FileName::new(format!("{}__{slug}.{EXTENSION}", day(date)))
        .map_err(|error| BackendError::malformed(format!("the name of {title:?}: {error}")))
}

/// The parts of a [`dated_name`] as a folder `<date>` and a name
/// `<slug>.<extension>`, for a kind that keeps one folder for each day.
pub fn day_folder_name(
    date: Timestamp,
    title: &str,
    extension: &str,
) -> Result<(BackendDirPath, FileName)> {
    let slug = slugify(title, SLUG_CODEPOINTS);
    let malformed =
        |error: PathError| BackendError::malformed(format!("the name of {title:?}: {error}"));
    let folder = BackendDirPath::parse(&day(Some(date))).map_err(malformed)?;
    let name = FileName::new(format!("{slug}.{extension}")).map_err(malformed)?;
    Ok((folder, name))
}

/// The folder and name of the page at `url`: a folder of its host, with its
/// port when it has one, and a slug of its path. The path `/` is `index`. A
/// long path keeps the end of its slug, because the end names the page. The
/// query and the fragment are not in the name, so two pages that differ only
/// there get the id fragment of a collision.
pub fn url_folder_name(url: &Url) -> Result<(BackendDirPath, FileName)> {
    let malformed =
        |error: PathError| BackendError::malformed(format!("the name of {url}: {error}"));
    let host = url
        .host_str()
        .ok_or_else(|| BackendError::malformed(format!("{url} has no host")))?;
    let folder = match url.port() {
        Some(port) => format!("{host}-{port}"),
        None => host.to_owned(),
    };
    let folder = BackendDirPath::parse(&folder).map_err(malformed)?;
    let path = url.path().trim_matches('/');
    let slug = if path.is_empty() {
        "index".to_owned()
    } else {
        let slug = slugify(path, usize::MAX);
        // The slug is ASCII, so each byte is a codepoint. The kept end starts
        // at a whole word.
        let start = slug.len().saturating_sub(SLUG_CODEPOINTS);
        let end = slug.get(start..).unwrap_or_default();
        let whole = start == 0 || slug.get(start - 1..start) == Some("-");
        match end.split_once('-') {
            Some((_, rest)) if !whole => rest.to_owned(),
            _ => end.to_owned(),
        }
    };
    let name = FileName::new(format!("{slug}.{EXTENSION}")).map_err(malformed)?;
    Ok((folder, name))
}

/// `path`, a folder or a file name that a source chose, composed (NFC): a
/// disk that ignores how accents are encoded holds one file for both forms.
/// A name with a leading dot is refused, because `ls` hides it, and so is a
/// name with a control character, because it garbles what the agent reads.
pub fn chosen_path(path: &str) -> std::result::Result<String, String> {
    let composed: String = path.nfc().collect();
    for name in composed.split('/') {
        if name.starts_with('.') {
            return Err(format!("{name:?} starts with a dot"));
        }
        if name.chars().any(char::is_control) {
            return Err(format!("{name:?} has a control character"));
        }
    }
    Ok(composed)
}

/// The day of `date`, or [`UNDATED`].
fn day(date: Option<Timestamp>) -> String {
    date.and_then(|at| at.utc())
        .map_or_else(|| UNDATED.to_string(), |at| at.date().to_string())
}

/// `name` with `__<fragment>` before its extension, for the second of two
/// records with one name. With no extension, or one too long to keep, the
/// fragment goes at the end. Only the stem is cut to fit in
/// [`MAX_NAME_BYTES`], because the fragment keeps the two records apart.
fn collision_name(name: &FileName, fragment: &str) -> Result<FileName, PathError> {
    let tail = format!("__{fragment}");
    let (stem, suffix) = match name.as_str().rsplit_once('.') {
        Some((stem, extension))
            if !stem.is_empty() && tail.len() + 1 + extension.len() < MAX_NAME_BYTES =>
        {
            (stem, format!("{tail}.{extension}"))
        }
        _ => (name.as_str(), tail),
    };
    let room = MAX_NAME_BYTES.saturating_sub(suffix.len());
    let (stem, _) = stem.split_at(stem.floor_char_boundary(room));
    FileName::new(format!("{stem}{suffix}"))
}

/// An ASCII slug from the first `max_codepoints` of `text`: lowercase
/// alphanumerics, every other run collapsed to a single `-`, and [`UNTITLED`]
/// when nothing survives.
///
/// Composed first, so text that differs only in how its accents are encoded
/// slugs the same way — otherwise the same record could land at two names
/// depending on which normalization the service happened to return.
fn slugify(text: &str, max_codepoints: usize) -> String {
    let composed: String = text.nfc().take(max_codepoints).collect();

    let mut out = String::with_capacity(composed.len());
    let mut pending_dash = false;
    for ch in composed.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_digit() || ch.is_ascii_lowercase() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            out.push(ch);
            pending_dash = false;
        } else {
            pending_dash = true;
        }
    }

    if out.is_empty() {
        UNTITLED.to_string()
    } else {
        out
    }
}

/// One line for a search result: the first [`PREVIEW_MAX_LINES`] lines that
/// are not blank, each trimmed, joined with `" | "`, and cut to
/// [`PREVIEW_MAX_CHARS`] characters.
pub fn preview(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(PREVIEW_MAX_LINES)
    {
        if !out.is_empty() {
            out.push_str(" | ");
        }
        out.push_str(line);
    }
    if let Some((byte, _)) = out.char_indices().nth(PREVIEW_MAX_CHARS) {
        out.truncate(byte);
    }
    out
}

/// The same id for the same content: 16 hex characters of the sha256 of
/// `kind` and `parts`.
pub fn content_id(kind: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in std::iter::once(&kind).chain(parts) {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    let digest = hash.finalize();
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The parsed templates of a record type, made the first time a record of the
/// type becomes a file. A template with a syntax error fails each render.
fn environment(templates: &'static Templates) -> Result<&'static Environment<'static>> {
    templates
        .parsed
        .get_or_init(|| {
            let mut env = Environment::new();
            // A field that the record does not have is a defect in the template.
            env.set_undefined_behavior(UndefinedBehavior::Strict);
            // A tag on its own line leaves no blank line, so a template reads
            // like its file and needs no `{%-` or `-%}`.
            env.set_syntax(
                SyntaxConfig::builder()
                    .keep_trailing_newline(true)
                    .trim_blocks(true)
                    .lstrip_blocks(true)
                    .build()
                    .map_err(|error| BackendError::malformed(error.to_string()))?,
            );
            env.set_auto_escape_callback(|_| AutoEscape::None);
            env.add_filter("date", date_filter);
            env.add_filter("slug", slug_filter);
            env.add_filter("yaml", yaml_filter);
            env.add_filter("preview", |text: &str| preview(text.as_bytes()));
            env.add_filter("fromjson", fromjson_filter);
            env.add_filter("first_sentence", first_sentence_filter);
            env.add_filter(
                "excerpt",
                |text: &str, terms: Serde<QueryTerms>, budget: usize| excerpt(&terms, text, budget),
            );
            if let Some(add) = templates.filters {
                add(&mut env);
            }
            let body = templates.body.map(|body| ("body", body));
            for (name, source) in body.into_iter().chain([("preview", templates.preview)]) {
                env.add_template(name, source)
                    .map_err(|error| template_error(name, &error))?;
            }
            Ok(env)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The file of `record`, as a fetch at `fetched_at` returned it, with its
/// content.
pub(crate) fn entry(record: &dyn FileProjection, fetched_at: Timestamp) -> Result<BackendEntry> {
    let dir = record.dir();
    let name = record.file_name()?;
    // A hash of the whole id, so that two ids that differ at any character,
    // also only by case, get two fragments.
    // shortcut: two ids whose hashes share their first 64 bits get one
    // fragment, and only the daemon log names the second record; use the full
    // hash when a mount can hold millions of records with one name.
    let fragment: String = Sha256::digest(record.id())
        .iter()
        .take(ID_FRAGMENT_BYTES)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let collision = collision_name(&name, &fragment)
        .map_err(|error| BackendError::malformed(format!("record {}: {error}", record.id())))?;

    let mut entry =
        BackendEntry::new(record.id(), dir.file(name)).with_disambiguated_path(dir.file(collision));
    entry.created_at = record.created_at().map(|at| at.0);
    entry.updated_at = record.updated_at().map(|at| at.0);
    entry.key = record.note_key().map(Arc::from);
    let context = context(record, fetched_at);
    let (bytes, body) = file_of(record, &context)?;
    let preview = match &body {
        Some(body) => render(record, "preview", &context! { body => body, ..context })?,
        None => render(record, "preview", &context)?,
    };
    entry.preview = Some(preview);
    Ok(entry.with_content(Content::new(bytes)))
}

/// The body of a whole record, as a fetch at `fetched_at` returned it.
pub(crate) fn content(record: &dyn FileProjection, fetched_at: Timestamp) -> Result<Content> {
    let (bytes, _) = file_of(record, &context(record, fetched_at))?;
    Ok(Content::new(bytes))
}

/// The bytes of the file of `record`, as its [`Body`] says, and the rendered
/// text of a template body, which its preview can read. Each path that makes
/// a file of a record takes this one decision.
fn file_of(record: &dyn FileProjection, context: &Value) -> Result<(Vec<u8>, Option<String>)> {
    match record.body() {
        Body::Raw(bytes) => Ok((bytes.to_vec(), None)),
        Body::Template if record.templates().body.is_none() => {
            Err(BackendError::malformed(format!(
                "record {}: its templates have no body template",
                record.id()
            )))
        }
        Body::Template => {
            let body = render(record, "body", context)?;
            Ok((body.clone().into_bytes(), Some(body)))
        }
    }
}

/// The record's fields, and the facts from its [`FileProjection`] methods and
/// its fetch, which win over a field of the same name.
fn context(record: &dyn FileProjection, fetched_at: Timestamp) -> Value {
    context! {
        id => record.id(),
        fetched_at => Serde(fetched_at),
        created_at => Serde(record.created_at()),
        updated_at => Serde(record.updated_at()),
        ..record.fields()
    }
}

fn render(record: &dyn FileProjection, name: &str, context: &Value) -> Result<String> {
    environment(record.templates())?
        .get_template(name)
        .and_then(|template| template.render(context))
        .map_err(|error| template_error(name, &error))
}

fn template_error(name: &str, error: &minijinja::Error) -> BackendError {
    BackendError::malformed(format!("template `{name}`: {error:#}"))
}

/// `YYYY-MM-DD` from RFC 3339 text, or `undated` for no time.
fn date_filter(value: Value) -> std::result::Result<String, minijinja::Error> {
    if value.is_none() || value.is_undefined() {
        return Ok(UNDATED.to_string());
    }
    value
        .as_str()
        .and_then(|text| OffsetDateTime::parse(text, &Rfc3339).ok())
        .map(|at| at.date().to_string())
        .ok_or_else(|| {
            minijinja::Error::new(
                ErrorKind::InvalidOperation,
                format!("date takes RFC 3339 text, not {value}"),
            )
        })
}

fn slug_filter(text: &str, max_codepoints: Option<usize>) -> String {
    slugify(text, max_codepoints.unwrap_or(SLUG_CODEPOINTS))
}

/// A YAML mapping for a record's metadata. A long value stays on one line, because
/// agents grep these files.
fn yaml_filter(value: Value) -> std::result::Result<String, minijinja::Error> {
    let options = serde_saphyr::ser_options! { folded_wrap_chars: usize::MAX };
    serde_saphyr::to_string_with_options(&value, options)
        .map_err(|error| minijinja::Error::new(ErrorKind::InvalidOperation, error.to_string()))
}

/// The value of JSON text, for a template of a record that a store keeps as
/// JSON. Text that is not JSON gives `none`.
fn fromjson_filter(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::from(()))
}

/// The first sentence of `text`, with its white space collapsed: the text up to
/// the first `.`, `!` or `?` that a space follows. A sentence longer than
/// `max_chars` is cut there and ends with `…`. A list of bullets has no
/// sentence end, so the cut still keeps it short.
fn first_sentence_filter(text: &str, max_chars: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = text.char_indices().peekable();
    let mut end = text.len();
    while let Some((index, ch)) = chars.next() {
        if matches!(ch, '.' | '!' | '?') && chars.peek().is_some_and(|(_, next)| *next == ' ') {
            end = index + ch.len_utf8();
            break;
        }
    }
    let (sentence, _) = text.split_at(end);
    match sentence.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", sentence.split_at(cut).0),
        None => sentence.to_string(),
    }
}

/// A file name for a tool. A character that a file name cannot hold becomes
/// `_`, and so does a leading dot. A name that is already taken, ignoring case,
/// gets a `_<n>` suffix, because a case-insensitive disk would keep one of them.
pub(crate) fn file_stem(tool: &str, taken: &mut std::collections::HashSet<String>) -> String {
    let safe: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(MAX_STEM)
        .collect();
    let mut stem = if safe.is_empty() {
        "_".to_string()
    } else {
        safe
    };
    if stem.starts_with('.') {
        stem.replace_range(..1, "_");
    }
    let mut base = stem.clone();
    let mut n = 2;
    while !taken.insert(stem.to_ascii_lowercase()) {
        // The suffix counts toward the cap, so a suffixed name stays within it.
        let suffix = format!("_{n}");
        base.truncate(MAX_STEM - suffix.len());
        stem = format!("{base}{suffix}");
        n += 1;
    }
    stem
}

/// The longest file name that a tool gets, before `.json`.
const MAX_STEM: usize = 200;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_projection::Timestamp;
    use crate::memory::MemoryEntry;
    use proptest::prelude::*;
    use std::time::{Duration, SystemTime};

    fn collision(name: &str, fragment: &str) -> String {
        collision_name(&FileName::new(name).unwrap(), fragment)
            .unwrap()
            .to_string()
    }

    /// An object that is a file itself: a PNG, whose bytes are not text.
    #[derive(serde::Serialize)]
    struct Picture {
        key: String,
        #[serde(skip)]
        bytes: Vec<u8>,
    }

    static PICTURE: Templates = Templates::preview_only("{{ key }} (image)");

    impl FileProjection for Picture {
        fn templates(&self) -> &'static Templates {
            &PICTURE
        }
        fn id(&self) -> &str {
            &self.key
        }
        fn file_name(&self) -> Result<FileName> {
            Ok(FileName::new("arch.png").unwrap())
        }
        fn body(&self) -> Body<'_> {
            Body::Raw(&self.bytes)
        }
    }

    #[test]
    fn a_raw_record_is_its_bytes_and_its_preview_still_comes_from_its_template() {
        let picture = Picture {
            key: "diagrams/arch.png".into(),
            bytes: vec![0x89, b'P', b'N', b'G', 0xff, 0x00],
        };
        let at = Timestamp(SystemTime::UNIX_EPOCH);

        let file = entry(&picture, at).unwrap();
        let whole = content(&picture, at).unwrap();

        assert_eq!(
            &file.content.unwrap().bytes[..],
            &[0x89, b'P', b'N', b'G', 0xff, 0x00],
            "the bytes as the store keeps them, not text"
        );
        assert_eq!(&whole.bytes[..], &[0x89, b'P', b'N', b'G', 0xff, 0x00]);
        assert_eq!(file.preview.as_deref(), Some("diagrams/arch.png (image)"));
    }

    /// A record that asks for its body template, which its templates lack.
    #[derive(serde::Serialize)]
    struct NoBody;

    impl FileProjection for NoBody {
        fn templates(&self) -> &'static Templates {
            &PICTURE
        }
        fn id(&self) -> &str {
            "no-body"
        }
        fn file_name(&self) -> Result<FileName> {
            Ok(FileName::new("x.md").unwrap())
        }
    }

    #[test]
    fn a_template_body_with_no_body_template_is_an_error_and_not_an_empty_file() {
        let at = Timestamp(SystemTime::UNIX_EPOCH);

        let error = entry(&NoBody, at).err().unwrap();

        assert!(error.to_string().contains("no body template"), "{error}");
        assert!(content(&NoBody, at).is_err());
    }

    #[test]
    fn a_dated_name_is_the_day_and_a_slug_of_the_title() {
        let day = Timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000));
        assert_eq!(
            dated_name(Some(day), "Rust Release").unwrap().to_string(),
            "2026-10-14__rust-release.md"
        );
        assert_eq!(
            dated_name(None, "!!!").unwrap().to_string(),
            "undated__untitled.md"
        );
    }

    #[test]
    fn a_url_folder_name_is_the_host_as_a_folder_and_a_slug_of_the_path() {
        let name = |url: &str| {
            let (folder, name) = url_folder_name(&Url::parse(url).unwrap()).unwrap();
            folder.file(name).to_string()
        };
        assert_eq!(
            name("https://www.aboutamazon.com/news/company-news/amazon-news-today?ref=x#top"),
            "www.aboutamazon.com/news-company-news-amazon-news-today.md"
        );
        assert_eq!(
            name("https://blog.rust-lang.org/"),
            "blog.rust-lang.org/index.md"
        );
        assert_eq!(
            name("http://localhost:8080/a_b.html"),
            "localhost-8080/a-b-html.md"
        );
        assert_eq!(
            name("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            "en.wikipedia.org/wiki-rust-programming-language.md"
        );
        let long = "https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/\
                    gateway-target-web-search-connector-setup.html";
        assert_eq!(
            name(long),
            "docs.aws.amazon.com/latest-devguide-gateway-target-web-search-connector-setup-html.md",
            "a long path keeps the whole words at the end of its slug"
        );
    }

    #[test]
    fn a_day_folder_name_is_the_day_as_a_folder_and_a_slug_of_the_title() {
        let day = Timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000));
        let (folder, name) = day_folder_name(day, "Rust Release?", "json").unwrap();
        assert_eq!(
            folder.file(name).to_string(),
            "2026-10-14/rust-release.json"
        );
        let (folder, name) = day_folder_name(day, "!!!", "md").unwrap();
        assert_eq!(folder.file(name).to_string(), "2026-10-14/untitled.md");
    }

    #[test]
    fn a_chosen_path_is_composed_and_refuses_a_leading_dot_or_a_control_character() {
        assert_eq!(
            chosen_path("cafe\u{301}/menu.csv").unwrap(),
            "caf\u{e9}/menu.csv"
        );
        assert!(
            chosen_path("team/.git")
                .unwrap_err()
                .contains("starts with a dot")
        );
        assert!(
            chosen_path(".env")
                .unwrap_err()
                .contains("starts with a dot")
        );
        assert!(
            chosen_path("a\u{1b}[2Jb.md")
                .unwrap_err()
                .contains("control character")
        );
        assert!(
            chosen_path("a\nb.md")
                .unwrap_err()
                .contains("control character")
        );
    }

    #[test]
    fn a_collision_puts_the_fragment_before_the_extension() {
        assert_eq!(
            collision("2026-08-20__rust-release.md", "web-1a2b"),
            "2026-08-20__rust-release__web-1a2b.md"
        );
        assert_eq!(collision("notes.txt", "n-1"), "notes__n-1.txt");
        assert_eq!(collision("README", "n-1"), "README__n-1");
        assert_eq!(collision(".env", "n-1"), ".env__n-1");
    }

    #[test]
    fn the_end_of_the_stem_is_what_gives_way_to_the_byte_limit() {
        // The fragment keeps two records with one name apart, so it is not cut.
        let long = format!("2026-08-20__{}.md", "a".repeat(MAX_NAME_BYTES - 15));
        let name = collision(&long, "web-1a2b");
        assert!(name.len() <= MAX_NAME_BYTES, "{} bytes", name.len());
        assert!(name.starts_with("2026-08-20__"), "{name}");
        assert!(name.ends_with("__web-1a2b.md"), "{name}");
    }

    #[test]
    fn shortening_a_stem_never_splits_a_character() {
        // An odd room, so a cut at a byte offset would land inside an `é`.
        let long = format!("{}.md", "é".repeat((MAX_NAME_BYTES - 3) / 2));
        let name = collision(&long, "web-1a2");
        assert!(name.len() <= MAX_NAME_BYTES, "{} bytes", name.len());
        assert!(name.ends_with("__web-1a2.md"), "{name}");
    }

    #[test]
    fn an_extension_too_long_to_keep_puts_the_fragment_at_the_end() {
        let long = format!("a.{}", "b".repeat(MAX_NAME_BYTES - 5));
        let name = collision(&long, "n-1");
        assert!(name.len() <= MAX_NAME_BYTES, "{} bytes", name.len());
        assert!(name.starts_with("a.bbb"), "{name}");
        assert!(name.ends_with("bb__n-1"), "{name}");
    }

    #[test]
    fn a_slug_keeps_only_lowercase_ascii_alphanumerics() {
        assert_eq!(slugify("Rust Release Notes", 64), "rust-release-notes");
        assert_eq!(slugify("AWS::GLUE::COLUMN", 64), "aws-glue-column");
    }

    #[test]
    fn a_run_of_separators_collapses_to_one_dash() {
        assert_eq!(slugify("a   ---  b", 64), "a-b");
    }

    #[test]
    fn a_slug_has_no_leading_or_trailing_dash() {
        // Both would read as part of the name rather than as a separator.
        assert_eq!(slugify("  leading", 64), "leading");
        assert_eq!(slugify("trailing  ", 64), "trailing");
        assert_eq!(slugify("!!!both!!!", 64), "both");
    }

    #[test]
    fn text_with_nothing_sluggable_is_untitled() {
        // Rather than an empty slug, which would make the name read as a date
        // with a stray separator.
        assert_eq!(slugify("", 64), UNTITLED);
        assert_eq!(slugify("!!!", 64), UNTITLED);
        assert_eq!(slugify("日本語", 64), UNTITLED);
    }

    #[test]
    fn only_the_first_codepoints_of_a_long_text_reach_the_slug() {
        assert_eq!(slugify("abcdef", 3), "abc");
    }

    #[test]
    fn the_same_text_slugs_the_same_however_its_accents_are_encoded() {
        // "é" as one codepoint and as "e" plus a combining acute are the same
        // text; a record must not land at two names depending on which one the
        // service returned.
        assert_eq!(slugify("caf\u{e9}", 64), slugify("cafe\u{301}", 64));
    }

    #[derive(serde::Serialize)]
    struct Doc {
        #[serde(skip)]
        templates: &'static Templates,
        key: &'static str,
        /// A field with the name of a `FileProjection` method.
        #[serde(rename = "id")]
        field_id: &'static str,
        #[serde(skip)]
        updated: Option<Timestamp>,
        /// The kind's own file name; with none, the dated name of the title.
        #[serde(skip)]
        file: Option<&'static str>,
        #[serde(skip)]
        folder: BackendDirPath,
        title: &'static str,
        meta: std::collections::BTreeMap<&'static str, serde_json::Value>,
    }

    impl FileProjection for Doc {
        fn templates(&self) -> &'static Templates {
            self.templates
        }

        fn id(&self) -> &str {
            self.key
        }

        fn updated_at(&self) -> Option<Timestamp> {
            self.updated
        }

        fn dir(&self) -> &BackendDirPath {
            &self.folder
        }

        fn file_name(&self) -> Result<FileName> {
            match self.file {
                Some(file) => {
                    FileName::new(file).map_err(|error| BackendError::malformed(error.to_string()))
                }
                None => dated_name(None, self.title),
            }
        }
    }

    /// `body` as the templates of one test, which a `static` cannot hold.
    fn templates(body: &'static str) -> &'static Templates {
        Box::leak(Box::new(Templates::new(body, Templates::PREVIEW_FROM_BODY)))
    }

    fn body(template: &'static str, doc: Doc) -> String {
        let doc = Doc {
            templates: templates(template),
            ..doc
        };
        String::from_utf8(
            content(&doc, crate::testing::fetched_at())
                .unwrap()
                .bytes
                .to_vec(),
        )
        .unwrap()
    }

    fn doc() -> Doc {
        Doc {
            templates: templates("x"),
            key: "p-1",
            field_id: "from-the-field",
            updated: None,
            file: None,
            folder: BackendDirPath::root(),
            title: "<b>Tom & Jerry</b>",
            meta: [
                ("count", serde_json::json!(3.0)),
                ("long", serde_json::json!("word ".repeat(40).trim_end())),
            ]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn a_filter_that_a_kind_adds_reaches_only_its_own_templates() {
        fn shout(env: &mut Environment<'static>) {
            env.add_filter("shout", |text: &str| text.to_uppercase());
        }
        let own = Box::leak(Box::new(
            Templates::new("{{ title | shout }}", Templates::PREVIEW_FROM_BODY).with_filters(shout),
        ));
        let rendered = content(
            &Doc {
                templates: own,
                ..doc()
            },
            crate::testing::fetched_at(),
        )
        .unwrap();
        assert_eq!(&*rendered.bytes, b"<B>TOM & JERRY</B>");
        let other = Doc {
            templates: templates("{{ title | shout }}"),
            ..doc()
        };
        assert!(
            content(&other, crate::testing::fetched_at()).is_err(),
            "another kind has no `shout`"
        );
    }

    #[test]
    fn a_body_is_not_escaped_and_keeps_its_trailing_newline() {
        assert_eq!(body("{{ title }}\n", doc()), "<b>Tom & Jerry</b>\n");
    }

    #[test]
    fn the_record_methods_win_over_a_field_of_the_same_name() {
        assert_eq!(body("{{ id }}", doc()), "p-1");
    }

    #[test]
    fn date_reads_rfc_3339_gives_undated_for_none_and_refuses_other_text() {
        assert_eq!(
            date_filter(Value::from("2026-10-14T09:30:00Z")).unwrap(),
            "2026-10-14"
        );
        assert_eq!(date_filter(Value::from(())).unwrap(), UNDATED);
        assert!(date_filter(Value::from("2026-10-14")).is_err());
    }

    #[test]
    fn the_context_has_the_update_time_from_the_method() {
        let doc = Doc {
            updated: Some(Timestamp(
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000),
            )),
            ..doc()
        };
        assert_eq!(body("{{ updated_at | date }}", doc), "2026-10-14");
    }

    #[test]
    fn the_context_has_the_fetch_time_as_rfc_3339_text() {
        assert_eq!(body("{{ fetched_at }}", doc()), "2026-10-14T09:30:00Z");
    }

    #[test]
    fn a_kind_names_its_own_file_and_a_collision_keeps_its_extension() {
        let entry = entry(
            &Doc {
                file: Some("notes.txt"),
                ..doc()
            },
            crate::testing::fetched_at(),
        )
        .unwrap();
        assert_eq!(entry.path.to_string(), "notes.txt");
        assert_eq!(
            entry.disambiguated_path.unwrap().to_string(),
            "notes__1dee6e3ec67dc803.txt"
        );
    }

    #[test]
    fn an_id_with_any_characters_still_makes_valid_names() {
        let entry = entry(
            &Doc {
                key: "a/b c:1234",
                ..doc()
            },
            crate::testing::fetched_at(),
        )
        .unwrap();
        assert_eq!(
            entry.disambiguated_path.unwrap().to_string(),
            "undated__b-tom-jerry-b__36c0fa9bc41d3187.md"
        );
    }

    /// Two ids that differ: ids with one long start, ids that differ only by
    /// case, and any two strings.
    fn distinct_ids() -> impl Strategy<Value = (String, String)> {
        let id = "[A-Za-z0-9-]{1,24}";
        let one_start = (id, "[A-Za-z0-9-]{0,8}", "[A-Za-z0-9-]{0,8}")
            .prop_map(|(start, one, two)| (format!("{start}{one}"), format!("{start}{two}")));
        let one_case = id.prop_map(|id| (id.to_ascii_lowercase(), id.to_ascii_uppercase()));
        prop_oneof![one_start, one_case, (any::<String>(), any::<String>())]
            .prop_filter("two distinct ids", |(one, two)| one != two)
    }

    proptest! {
        #[test]
        fn two_records_with_one_title_get_two_collision_names((one, two) in distinct_ids()) {
            let collision = |id: &str| {
                let record = MemoryEntry {
                    id: id.to_owned(),
                    text: "Deploys freeze on Fridays".to_owned(),
                    ..MemoryEntry::default()
                };
                entry(&record, crate::testing::fetched_at()).map(|entry| entry.disambiguated_path)
            };
            prop_assert_ne!(collision(&one)?, collision(&two)?);
        }
    }

    #[test]
    fn slug_takes_an_optional_length() {
        assert_eq!(slug_filter("Tom & Jerry", None), "tom-jerry");
        assert_eq!(slug_filter("Tom & Jerry", Some(3)), "tom");
    }

    #[test]
    fn yaml_keeps_a_long_value_on_one_line() {
        let yaml = body("{{ meta | yaml }}", doc());
        assert_eq!(yaml.lines().count(), 2, "{yaml}");
        assert!(yaml.starts_with("count: 3.0\nlong: word word"), "{yaml}");
    }

    #[test]
    fn fromjson_gives_the_fields_of_json_text_and_none_for_other_text() {
        let value = fromjson_filter(r#"{"intent":"To migrate.","turns":[1,2]}"#);
        assert_eq!(
            value.get_attr("intent").unwrap().as_str(),
            Some("To migrate.")
        );
        assert_eq!(value.get_attr("turns").unwrap().len(), Some(2));
        assert!(fromjson_filter("Deploys freeze on Fridays").is_none());
    }

    #[test]
    fn first_sentence_ends_at_the_first_stop_that_a_space_follows() {
        assert_eq!(
            first_sentence_filter("The POM was upgraded.  Then\n the tests ran.", 200),
            "The POM was upgraded."
        );
        assert_eq!(
            first_sentence_filter("Version 1.2 shipped! Done.", 200),
            "Version 1.2 shipped!"
        );
        assert_eq!(
            first_sentence_filter("No stop at all", 200),
            "No stop at all"
        );
        assert_eq!(
            first_sentence_filter("Is it done? Yes.", 200),
            "Is it done?"
        );
        assert_eq!(first_sentence_filter("ééééé", 3), "ééé…");
        assert_eq!(first_sentence_filter("", 3), "");
    }

    #[test]
    fn empty_content_previews_as_empty() {
        assert_eq!(preview(b""), "");
        assert_eq!(preview(b"\n\n   \n\t\n"), "");
    }

    #[test]
    fn a_single_line_is_returned_trimmed() {
        assert_eq!(preview(b"  idempotency keys  \n"), "idempotency keys");
    }

    #[test]
    fn blank_lines_are_skipped_and_lines_join_with_a_pipe() {
        let content = b"first\n\n  \nsecond\n\nthird";
        assert_eq!(preview(content), "first | second | third");
    }

    #[test]
    fn only_the_first_few_lines_are_kept() {
        let got = preview(b"one\ntwo\nthree\nfour\nfive");
        assert_eq!(got.split(" | ").count(), PREVIEW_MAX_LINES);
        assert_eq!(got, "one | two | three");
    }

    #[test]
    fn crlf_line_endings_do_not_leak_a_carriage_return() {
        assert_eq!(preview(b"first\r\nsecond\r\n"), "first | second");
    }

    #[test]
    fn a_long_line_is_capped_at_the_char_budget() {
        let content = "x".repeat(500);
        let got = preview(content.as_bytes());
        assert_eq!(got.chars().count(), PREVIEW_MAX_CHARS);
    }

    #[test]
    fn truncation_does_not_split_a_multi_byte_char() {
        // '☃' is 3 bytes, so a byte-wise cut at PREVIEW_MAX_CHARS would land
        // mid-char and panic.
        let content = "☃".repeat(500);
        let got = preview(content.as_bytes());
        assert_eq!(got.chars().count(), PREVIEW_MAX_CHARS);
        assert!(got.chars().all(|c| c == '☃'));
    }

    #[test]
    fn invalid_utf8_degrades_instead_of_failing() {
        let got = preview(&[b'o', b'k', 0xff, b'!']);
        assert!(got.starts_with("ok"), "got {got:?}");
        assert!(got.ends_with('!'), "got {got:?}");
    }

    #[test]
    fn a_content_id_is_hex_only_and_differs_by_kind() {
        let id = content_id("web", &["https://rust-lang.org/r", "Rust 1.98.0 shipped."]);
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        assert_ne!(
            id,
            content_id("kb", &["https://rust-lang.org/r", "Rust 1.98.0 shipped."])
        );
    }
}
