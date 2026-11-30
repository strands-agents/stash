//! A note: one file of the local store, `memories/<session>/<slug>.md`, or
//! `memories/<slug>.md` for a note with no session. The CLI and the daemon both
//! check a note with [`entry`], and the daemon saves it with [`save`].

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use stash_backend::{NoteCopy, SessionId};
use stash_persistence::WriteOptions;

/// The folder of the note files below the root of the local store.
pub const MEMORIES: &str = "memories";
/// The folder below the root of the local store that the agent writes in.
pub const SCRATCHPAD: &str = "scratchpad";

/// The path of the file of the note `name` ([`Note::name`]) below the root of
/// the local store.
pub fn path_of(name: &str) -> String {
    format!("{MEMORIES}/{name}.md")
}

/// The sections of a note: the only `##` headings that its body can hold.
pub const SECTIONS: [&str; 4] = ["Key facts", "Workflows", "Decisions", "Diagnosis"];

pub const MAX_SLUG_CHARS: usize = 64;
/// A slug that is longer, or that does not hold its whole topic, keeps at most
/// this many characters, and then `-` and [`SLUG_HASH_CHARS`] characters of a
/// hash of the folded topic.
const CUT_SLUG_CHARS: usize = 55;
const SLUG_HASH_CHARS: usize = 8;
const STORE_ID_CHARS: usize = 32;
pub const MAX_TOPIC_CHARS: usize = 200;
pub const MAX_BODY_CHARS: usize = 16_000;

/// Why a note is refused. The text names the reason, so that an agent can fix
/// the note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    NoSlug,
    TitleLength { chars: usize },
    BodyLength { chars: usize },
    UnknownSection(String),
    RepeatedSection(&'static str),
    NoSection,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::NoSlug => {
                f.write_str("the topic has no ASCII letter or digit, so it gives no file name")
            }
            Refused::TitleLength { chars } => write!(
                f,
                "the topic has {chars} characters; a topic holds at most {MAX_TOPIC_CHARS}"
            ),
            Refused::BodyLength { chars: 0 } => f.write_str("the body is empty"),
            Refused::BodyLength { chars } => write!(
                f,
                "the body has {chars} characters; a note holds at most {MAX_BODY_CHARS}"
            ),
            Refused::UnknownSection(heading) => write!(
                f,
                "the heading `## {heading}` is not a section of a note; use only {}",
                sections()
            ),
            Refused::RepeatedSection(section) => write!(
                f,
                "the body has `## {section}` more than once; use each of {} at most once",
                sections()
            ),
            Refused::NoSection => write!(
                f,
                "the body has no section; use one or more of {}",
                sections()
            ),
        }
    }
}

impl std::error::Error for Refused {}

/// The headings of [`SECTIONS`], for a message.
pub(crate) fn sections() -> String {
    SECTIONS.map(|section| format!("`## {section}`")).join(", ")
}

/// One note to save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub slug: String,
    pub body: String,
    /// The session that saved the note. The note is in the folder of that
    /// session, so only that session can replace it.
    pub session: Option<SessionId>,
}

impl Note {
    /// The path of the note below `memories/` with no `.md`, which names one
    /// note of the store: `<session>/<slug>`, or `<slug>` with no session.
    pub fn name(&self) -> String {
        match &self.session {
            Some(session) => format!("{session}/{}", self.slug),
            None => self.slug.clone(),
        }
    }

    /// The path of the file of the note below the root of the local store.
    pub fn path(&self) -> String {
        path_of(&self.name())
    }

    /// The file of the note: its body, as the agent wrote it. Its folder names
    /// its session, and its file name the slug of its topic.
    pub fn text(&self) -> String {
        format!("{}\n", self.body)
    }

    /// The copy of the note that a source keeps, for the store `store`, saved
    /// at `saved_at`: the text of its file.
    pub fn copy(&self, store: &str, saved_at: SystemTime) -> NoteCopy {
        NoteCopy {
            store: store.to_string(),
            name: self.name(),
            text: self.text(),
            saved_at,
        }
    }
}

/// The note `topic` with `body`, if it passes each check that needs no saved
/// note. The topic, on one line, gives the slug, and the body loses its blank
/// end lines.
pub fn entry(topic: &str, body: &str) -> Result<Note, Refused> {
    let topic = topic.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = body.trim_end().trim_start_matches(['\n', '\r']).to_string();
    let slug = slug(&topic)?;
    let chars = topic.chars().count();
    if chars > MAX_TOPIC_CHARS {
        return Err(Refused::TitleLength { chars });
    }
    let chars = body.chars().count();
    if chars == 0 || chars > MAX_BODY_CHARS {
        return Err(Refused::BodyLength { chars });
    }
    check_sections(&body)?;
    Ok(Note {
        slug,
        body,
        session: None,
    })
}

/// Write the file of `note` below `dir`, the folder of the local store, in
/// place of the file of the note with its slug and its session. Give its
/// path, and whether a file was at that path before the save. The save renames
/// a whole new read-only file into place, so a crash leaves the old file or
/// the new one. The folders below `dir` are made, but not `dir`.
/// Stash keeps no other copy and no record of the file: an edit or a delete by
/// someone else stays until the next save of the note.
pub fn save(dir: &Path, note: &Note) -> Result<(PathBuf, bool), String> {
    let file = dir.join(note.path());
    let error = |error: &dyn fmt::Display| format!("{}: {error}", file.display());
    let mut folder = dir.join(MEMORIES);
    make_dir(&folder).map_err(|e| error(&e))?;
    if let Some(session) = &note.session {
        folder.push(session.as_str());
        make_dir(&folder).map_err(|e| error(&e))?;
    }
    let read_only = WriteOptions {
        mode: 0o444,
        mtime: None,
    };
    let replaced = file.try_exists().map_err(|e| error(&e))?;
    stash_persistence::write_atomic_with(&file, note.text().as_bytes(), read_only)
        .map_err(|e| error(&e))?;
    Ok((file, replaced))
}

/// The name of each note file below `dir`, the folder of the local store, as
/// [`Note::name`] gives it: each `.md` file in `memories/` and in the folder
/// of each session. No folder holds no note.
pub fn names(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir.join(MEMORIES)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        read => read?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            names.extend(md_stem(&path));
            continue;
        }
        let Some(session) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        for file in fs::read_dir(&path)? {
            if let Some(stem) = md_stem(&file?.path()) {
                names.push(format!("{session}/{stem}"));
            }
        }
    }
    names.sort();
    Ok(names)
}

/// The name of `file` with no `.md`, when it is a Markdown file.
fn md_stem(file: &Path) -> Option<String> {
    if file.extension()? != "md" {
        return None;
    }
    Some(file.file_stem()?.to_str()?.to_string())
}

/// The ID of the store in `file`: 32 random hex characters, made at the first
/// call and then only read. The key of each copy of a note holds it, so the
/// copies of two mounts with one name on two hosts have different keys. The
/// folder of `file` must exist.
pub fn store_id(file: &Path) -> io::Result<String> {
    match fs::read_to_string(file) {
        Ok(text) => {
            // An editor can end the file with a newline.
            let id = text.trim_end();
            if id.len() == STORE_ID_CHARS
                && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Ok(id.to_string());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} does not hold {STORE_ID_CHARS} lowercase hex characters",
                    file.display()
                ),
            ));
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Err(_) => {}
    }
    let mut bytes = [0u8; STORE_ID_CHARS / 2];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    stash_persistence::write_atomic_in_existing_dir(file, id.as_bytes())?;
    Ok(id)
}

/// Make the folder `dir`, but not its parent. A folder that exists is fine.
fn make_dir(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Each `##` heading of `body` is one of [`SECTIONS`], each at most once, and
/// one or more is there. As in CommonMark, a line in a fenced code block, a
/// line indented by 4 spaces, and a `###` heading are not `##` headings.
fn check_sections(body: &str) -> Result<(), Refused> {
    let mut seen: Vec<&'static str> = Vec::new();
    let mut fence: Option<&str> = None;
    for line in body.lines() {
        let indented = line.trim_start();
        if let Some(mark) = ["```", "~~~"]
            .into_iter()
            .find(|mark| indented.starts_with(mark))
        {
            // Only a fence of the same character closes a fence.
            match fence {
                None => fence = Some(mark),
                Some(open) if open == mark => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_some() || line.starts_with("    ") {
            continue;
        }
        let Some(heading) = line.trim_start_matches(' ').strip_prefix("##") else {
            continue;
        };
        if !(heading.is_empty() || heading.starts_with([' ', '\t'])) {
            continue;
        }
        let heading = heading.trim();
        let Some(section) = SECTIONS.into_iter().find(|section| *section == heading) else {
            return Err(Refused::UnknownSection(heading.to_string()));
        };
        if seen.contains(&section) {
            return Err(Refused::RepeatedSection(section));
        }
        seen.push(section);
    }
    if seen.is_empty() {
        return Err(Refused::NoSection);
    }
    Ok(())
}

/// The slug of `topic`: its ASCII letters and digits in lowercase, with one
/// `-` for each run of other characters between them, and at most
/// [`MAX_SLUG_CHARS`] characters. The folded topic is the topic in ASCII
/// lowercase, with one `-` for each run of whitespace. When the slug is not the
/// folded topic, or is too long, it is cut and ends with the start of the
/// sha256 of the folded topic. So two topics that give one slug give two notes,
/// and only a topic with the same folded topic replaces a note. A topic whose
/// slug collides is not refused, because the agent would then have to save
/// the note again.
fn slug(topic: &str) -> Result<String, Refused> {
    let mut slug = String::new();
    let mut gap = false;
    for ch in topic.chars() {
        if ch.is_ascii_alphanumeric() {
            if gap && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch.to_ascii_lowercase());
            gap = false;
        } else {
            gap = true;
        }
    }
    if slug.is_empty() {
        return Err(Refused::NoSlug);
    }
    let folded = topic
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    if slug == folded && slug.len() <= MAX_SLUG_CHARS {
        return Ok(slug);
    }
    let hash: String = Sha256::digest(folded.as_bytes())
        .iter()
        .take(SLUG_HASH_CHARS / 2)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // The slug is ASCII, so each character is one byte.
    slug.truncate(CUT_SLUG_CHARS);
    Ok(format!("{}-{hash}", slug.trim_end_matches('-')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(topic: &str, body: &str) -> Result<Note, Refused> {
        entry(topic, body)
    }

    fn checked(topic: &str, body: &str) -> Result<String, Refused> {
        note(topic, body).map(|note| note.slug)
    }

    /// A body of one `## Key facts` section that holds `text`.
    fn facts(text: &str) -> String {
        format!("## Key facts\n{text}")
    }

    const ALLOWED: &str = "`## Key facts`, `## Workflows`, `## Decisions`, `## Diagnosis`";

    #[test]
    fn a_topic_gives_lowercase_letters_and_digits_with_one_dash_for_each_run() {
        for (topic, expected) in [
            ("Build steps", "build-steps"),
            ("  BUILD  steps ", "build-steps"),
            ("build-steps", "build-steps"),
            ("API v2 limits", "api-v2-limits"),
        ] {
            assert_eq!(slug(topic).as_deref(), Ok(expected), "{topic:?}");
        }
        let longest = "a".repeat(MAX_SLUG_CHARS);
        assert_eq!(
            slug(&longest).unwrap(),
            longest,
            "64 characters are not cut"
        );
        assert_eq!(slug(&"x".repeat(100)).unwrap().len(), MAX_SLUG_CHARS);
    }

    #[test]
    fn a_long_slug_is_cut_and_ends_with_a_hash_of_the_whole_slug() {
        // Longer than 64 characters, so a plain cut gives one file for both.
        let start = "a".repeat(70);
        let first = slug(&format!("{start} first")).unwrap();

        // sha256("a" * 70 + "-first"), computed apart from this code.
        assert_eq!(first, format!("{}-c2d2e004", "a".repeat(55)));
        assert_eq!(
            slug(&format!("{start}-First")).unwrap(),
            first,
            "the same folded topic gives the same file"
        );
        assert_ne!(
            slug(&format!("{start} second")).unwrap(),
            first,
            "two long topics that start the same give two files"
        );
        assert_eq!(
            slug(&format!("{} {}", "a".repeat(54), "b".repeat(20))).unwrap(),
            format!("{}-f5a38772", "a".repeat(54)),
            "a cut that ends with a dash loses it"
        );
    }

    #[test]
    fn a_topic_that_its_slug_does_not_hold_whole_ends_with_a_hash_of_the_folded_topic() {
        // sha256 of each folded topic, computed apart from this code.
        for (topic, expected) in [
            ("C++ tips", "c-tips-1015d6c0"),
            ("C# tips", "c-tips-e8806c27"),
            ("  Build -- steps!  ", "build-steps-3b88e73c"),
            ("Café 2 notes", "caf-2-notes-835e636e"),
            ("API_v2/limits", "api-v2-limits-ddcc1666"),
        ] {
            assert_eq!(slug(topic).as_deref(), Ok(expected), "{topic:?}");
        }
        assert_eq!(
            slug(&format!("{} first!", "a".repeat(70))).unwrap(),
            format!("{}-de5d08c1", "a".repeat(55)),
            "a long topic gives at most 64 characters"
        );
    }

    #[test]
    fn a_file_name_given_as_the_topic_names_the_same_note() {
        let long = format!("{} first!", "a".repeat(70));
        for topic in ["C++ tips", "C tips", "Build steps", "Café 2 notes", &long] {
            let name = slug(topic).unwrap();
            assert_eq!(slug(&name), Ok(name.clone()), "{topic:?}");
        }
        assert_eq!(
            slug("c-tips-1015d6c0"),
            slug("C++ tips"),
            "a topic that spells a hashed name shares its file"
        );
    }

    #[test]
    fn a_topic_with_no_letter_or_digit_is_refused() {
        for topic in ["", "  ", "!!", "日本語"] {
            assert_eq!(
                checked(topic, &facts("- a fact")),
                Err(Refused::NoSlug),
                "{topic:?}"
            );
        }
        assert_eq!(
            Refused::NoSlug.to_string(),
            "the topic has no ASCII letter or digit, so it gives no file name"
        );
    }

    #[test]
    fn a_note_file_is_its_body_with_no_blank_ends() {
        let note = note(
            "Build\nsteps",
            "\n\nBuild steps: lint first\n\n## Key facts\n- Run `make lint` before `make test-unit`.\n\n",
        )
        .unwrap();

        assert_eq!(note.path(), "memories/build-steps.md");
        assert_eq!(
            note.text(),
            "Build steps: lint first\n\n## Key facts\n- Run `make lint` before `make test-unit`.\n"
        );
    }

    #[test]
    fn the_note_template_holds_the_four_sections_of_the_check_in_order() {
        let headings: Vec<&str> = stash_prompts::NOTE_BODY
            .lines()
            .filter_map(|line| line.strip_prefix("## "))
            .collect();
        assert_eq!(headings, SECTIONS);
    }

    #[test]
    fn the_sections_come_in_any_order_and_each_is_optional() {
        for body in [
            "## Key facts\n- `ENOSPC` from `cargo build` (true when: /tmp is full; evidence: df)",
            "## Diagnosis\n- hypothesis [open]: the cache is cold\n\n## Workflows\n- run it",
            "## Decisions\n- keep it because it is small\n## Key facts\n- a fact\n\
             ## Workflows\n- a step\n## Diagnosis\n- a chain",
            "A line before the first section.\n\n## Decisions\n- a decision",
        ] {
            assert_eq!(checked("Topic", body).as_deref(), Ok("topic"), "{body:?}");
        }
    }

    #[test]
    fn a_heading_outside_the_four_sections_is_refused_and_the_refusal_names_the_four() {
        for (heading, name) in [
            ("## Notes", "Notes"),
            ("## key facts", "key facts"),
            ("##", ""),
            ("   ## Notes", "Notes"),
        ] {
            let refused = checked(
                "Topic",
                &format!("## Key facts\n- a fact\n{heading}\n- more"),
            )
            .unwrap_err();

            assert_eq!(refused, Refused::UnknownSection(name.into()), "{heading:?}");
            assert_eq!(
                refused.to_string(),
                format!("the heading `## {name}` is not a section of a note; use only {ALLOWED}")
            );
        }
    }

    #[test]
    fn a_note_with_no_section_is_refused() {
        let refused = checked("Topic", "- Run `make lint`.\n### Details\n- more").unwrap_err();

        assert_eq!(refused, Refused::NoSection);
        assert_eq!(
            refused.to_string(),
            format!("the body has no section; use one or more of {ALLOWED}")
        );
    }

    #[test]
    fn a_repeated_section_is_refused() {
        let refused = checked(
            "Topic",
            "## Key facts\n- one\n## Workflows\n- a step\n## Key facts\n- two",
        )
        .unwrap_err();

        assert_eq!(refused, Refused::RepeatedSection("Key facts"));
        assert_eq!(
            refused.to_string(),
            format!(
                "the body has `## Key facts` more than once; use each of {ALLOWED} at most once"
            )
        );
    }

    #[test]
    fn a_hash_line_in_code_or_a_lower_heading_is_not_a_section() {
        for body in [
            "## Workflows\n- Build:\n  ```make\n## Build\nall:\n  ```\n",
            "## Workflows\n~~~\n```\n## Build\n~~~\n",
            "## Workflows\n    ## Build\n",
            "## Workflows\n### Details\n##not a heading\n",
        ] {
            assert_eq!(checked("Topic", body).as_deref(), Ok("topic"), "{body:?}");
        }
    }

    #[test]
    fn a_topic_over_the_limit_is_refused() {
        assert_eq!(
            checked(&"a".repeat(MAX_TOPIC_CHARS), &facts("- a fact")).as_deref(),
            Ok(format!("{}-c2a908d9", "a".repeat(55)).as_str())
        );
        let over = checked(&"a".repeat(MAX_TOPIC_CHARS + 1), &facts("- a fact"));
        assert_eq!(
            over.unwrap_err().to_string(),
            "the topic has 201 characters; a topic holds at most 200"
        );
    }

    #[test]
    fn a_body_that_is_empty_or_too_long_is_refused() {
        assert_eq!(
            checked("Topic", " \n\n"),
            Err(Refused::BodyLength { chars: 0 })
        );
        let full = facts(&"é".repeat(MAX_BODY_CHARS - facts("").chars().count()));
        assert_eq!(
            checked("Topic", &full).as_deref(),
            Ok("topic"),
            "the limit counts characters, not bytes"
        );
        let over = checked("Topic", &format!("{full}a"));
        assert_eq!(
            over.unwrap_err().to_string(),
            "the body has 16001 characters; a note holds at most 16000"
        );
    }

    /// The folder of a local store, in a new scratch folder.
    fn scratch(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("stash-notes-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("local")).unwrap();
        root.join("local")
    }

    /// Remove the scratch folder of `dir`. The note files are read-only, but
    /// their folders are not, so the removal works.
    fn cleanup(dir: &Path) {
        fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    fn read(dir: &Path, path: &str) -> String {
        fs::read_to_string(dir.join(path)).unwrap()
    }

    /// The note `topic` with `body`, saved by `session`.
    fn of(session: Option<&str>, topic: &str, body: &str) -> Note {
        Note {
            session: session.map(|id| SessionId::try_from(id).unwrap()),
            ..note(topic, &facts(body)).unwrap()
        }
    }

    #[test]
    fn a_saved_note_is_its_read_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("save");
        let first = note("Build steps", &facts("- make lint")).unwrap();

        let saved = save(&dir, &first);

        let file = dir.join("memories/build-steps.md");
        let text = fs::read_to_string(&file).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        cleanup(&dir);
        assert_eq!(saved, Ok((file, false)), "the first save replaces nothing");
        assert_eq!(text, first.text());
        assert_eq!(mode, 0o444, "the mount shows the note read-only");
    }

    #[test]
    fn a_session_replaces_its_own_note_with_the_whole_text() {
        let dir = scratch("replace");
        save(&dir, &of(Some("s-1"), "Build steps", "- make lint")).unwrap();

        let replaced = save(
            &dir,
            &of(Some("s-1"), "build STEPS", "- make lint\n- make ci"),
        );

        let text = read(&dir, "memories/s-1/build-steps.md");
        cleanup(&dir);
        assert_eq!(
            replaced.map(|(_, replaced)| replaced),
            Ok(true),
            "the save says that it replaced the note"
        );
        assert_eq!(
            text,
            of(Some("s-1"), "build STEPS", "- make lint\n- make ci").text()
        );
    }

    #[test]
    fn each_session_keeps_its_own_note_of_a_topic_in_its_own_folder() {
        let dir = scratch("other-session");
        save(&dir, &of(Some("s-1"), "Build steps", "- make lint")).unwrap();

        let other = save(&dir, &of(Some("s-2"), "Build steps", "- other"));
        let none = save(&dir, &of(None, "Build steps", "- none"));
        let replaced = save(&dir, &of(Some("s-1"), "Build steps", "- make ci"));

        let texts = [
            "memories/s-1/build-steps.md",
            "memories/s-2/build-steps.md",
            "memories/build-steps.md",
        ]
        .map(|path| read(&dir, path));
        cleanup(&dir);
        assert!(other.is_ok() && none.is_ok() && replaced.is_ok());
        assert_eq!(
            texts,
            [
                of(Some("s-1"), "Build steps", "- make ci").text(),
                of(Some("s-2"), "Build steps", "- other").text(),
                of(None, "Build steps", "- none").text(),
            ],
            "a session replaces only its own note"
        );
    }

    #[test]
    fn topics_that_give_one_slug_keep_their_own_notes_and_each_topic_replaces_its_own() {
        let dir = scratch("one-slug");
        let topics = ["C++ tips", "C# tips", "C tips"];
        let replaced =
            topics.map(|topic| save(&dir, &of(Some("s-1"), topic, &format!("- about {topic}"))));

        let again = of(Some("s-1"), "c++  TIPS", "- more about C++");
        let again_replaced = save(&dir, &again).map(|(_, replaced)| replaced);

        let texts = topics.map(|topic| read(&dir, &of(Some("s-1"), topic, "").path()));
        let names = names(&dir).unwrap();
        cleanup(&dir);
        assert_eq!(names.len(), 3, "one note for each topic: {names:?}");
        assert_eq!(
            replaced.map(|saved| saved.map(|(_, replaced)| replaced)),
            [Ok(false), Ok(false), Ok(false)],
            "no topic replaces the note of another"
        );
        assert_eq!(again_replaced, Ok(true));
        assert_eq!(
            texts,
            [
                again.text(),
                of(None, "C# tips", "- about C# tips").text(),
                of(None, "C tips", "- about C tips").text(),
            ],
            "the same topic replaces only its own note"
        );
    }

    #[test]
    fn a_note_with_no_session_is_replaced_by_a_save_with_its_topic() {
        let dir = scratch("no-session");
        save(&dir, &of(None, "Build steps", "- make lint")).unwrap();

        let again = save(&dir, &of(None, "BUILD-steps", "- make ci"));

        let text = read(&dir, "memories/build-steps.md");
        cleanup(&dir);
        assert!(again.is_ok(), "{again:?}");
        assert_eq!(text, of(None, "BUILD-steps", "- make ci").text());
    }

    #[test]
    fn a_note_file_has_no_front_matter_and_its_folder_names_its_session() {
        let saved = of(Some("s-1"), "Build steps", "- make lint");

        assert_eq!(saved.text(), "## Key facts\n- make lint\n");
        assert_eq!(saved.path(), "memories/s-1/build-steps.md");
    }

    #[test]
    fn a_copy_is_the_note_file_with_the_key_of_its_store_and_name() {
        let saved = note("Build steps", &facts("- make lint")).unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_793_901_731);

        let copy = saved.copy("3f9c0d", at);

        assert_eq!(copy.key(), "3f9c0d:build-steps");
        assert_eq!(
            of(Some("s-1"), "Build steps", "- make lint")
                .copy("3f9c0d", at)
                .key(),
            "3f9c0d:s-1/build-steps",
            "each session has its own key"
        );
        assert_eq!(copy.text, saved.text());
        assert_eq!(copy.saved_at, at);
    }

    #[test]
    fn the_names_are_each_note_file_of_the_store_and_of_each_session() {
        let dir = scratch("names");
        save(&dir, &of(Some("s-1"), "Build steps", "- make lint")).unwrap();
        save(&dir, &of(None, "Release", "- tag it")).unwrap();
        fs::write(dir.join("memories/s-1/draft.txt"), "not a note").unwrap();

        let names = names(&dir);
        let none = super::names(&dir.join("gone"));

        cleanup(&dir);
        assert_eq!(names.unwrap(), ["release", "s-1/build-steps"]);
        assert_eq!(
            none.unwrap(),
            Vec::<String>::new(),
            "no folder holds no note"
        );
    }

    #[test]
    fn the_store_id_is_made_at_the_first_call_and_read_the_same_after() {
        let dir = scratch("id");
        let file = dir.join("store-id");

        let first = store_id(&file).unwrap();
        let later = store_id(&file).unwrap();
        let other = store_id(&dir.join("other-id")).unwrap();

        cleanup(&dir);
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()), "{first}");
        assert_eq!(later, first);
        assert_ne!(other, first, "each store gets its own ID");
    }

    #[test]
    fn an_edited_store_id_is_an_error_and_not_a_new_id() {
        let dir = scratch("id-edited");
        let file = dir.join("store-id");
        let id = store_id(&file).unwrap();
        let edit = format!("z{}", id.get(1..).unwrap());
        fs::write(&file, &edit).unwrap();

        let edited = store_id(&file);

        let kept = fs::read_to_string(&file).unwrap();
        cleanup(&dir);
        assert_eq!(edited.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(kept, edit, "the file is not written again");
    }

    #[test]
    fn a_store_id_that_an_editor_ended_with_a_newline_is_the_same_id() {
        let dir = scratch("id-newline");
        let file = dir.join("store-id");
        let id = store_id(&file).unwrap();
        fs::write(&file, format!("{id}\n")).unwrap();

        let read = store_id(&file);

        cleanup(&dir);
        assert_eq!(read.unwrap(), id);
    }

    #[test]
    fn a_save_replaces_a_note_file_that_someone_edited_and_leaves_no_temporary_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("edited");
        let file = dir.join("memories/s-1/build-steps.md");
        save(&dir, &of(Some("s-1"), "Build steps", "- make lint")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&file, "an edit by hand").unwrap();

        let saved = save(&dir, &of(Some("s-1"), "Build steps", "- make ci"));

        let text = fs::read_to_string(&file).unwrap();
        let names: Vec<_> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        cleanup(&dir);
        assert!(saved.is_ok(), "{saved:?}");
        assert_eq!(text, of(Some("s-1"), "Build steps", "- make ci").text());
        assert_eq!(names, ["build-steps.md"], "no temporary file stays");
    }

    #[test]
    fn a_save_whose_store_folder_is_gone_fails_and_makes_no_folder() {
        let dir = scratch("no-parent");
        let gone = dir.join("gone");

        let refused = save(&gone, &note("Topic", &facts("- a fact")).unwrap());

        let made = gone.exists();
        cleanup(&dir);
        assert!(refused.is_err());
        assert!(!made);
    }
}
