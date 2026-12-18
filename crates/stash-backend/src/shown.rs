//! What the agent sees of a result: the one-line summary and the text of a
//! tool call, and the previews that a `stash search` listing shows within
//! its budget. The daemon counts each as `stash.content.surfaced`.

mod blobs;
mod fit;
mod preview;
pub(crate) use preview::cut;
mod segments;
pub(crate) mod summary;
mod view;

use std::borrow::Cow;

use segments::Part;

use crate::tool_result::{Presentation, RecordRole};

/// The most characters of a tool call's result that `stash tool call` prints:
/// the text of its files, and for a call in the kind's own layout, the text of
/// its inline files and its folder lines together.
pub const INLINE_LIMIT: usize = 20_000;

/// The most characters of one file of a long result that print whole.
pub const SMALL_BLOCK: usize = 2_000;

/// The most characters that one file over [`INLINE_LIMIT`] prints: the start of
/// the answer, or its view with rows cut, and its note. Each character stays in
/// the context of the agent, and each later model call reads it again.
const FILL_LIMIT: usize = 15_000;

/// The most preview text in one search listing, over every `--path`. An agent
/// harness replaces a command's output above about 30,000 characters with a
/// short stub. The paths, and the one line of each hit after the budget, add
/// about 300 characters for each hit, so a usual `--top-k` stays below that.
pub const LISTING_BUDGET_CHARS: usize = 20_000;

/// Once the budget is spent, each later hit shows this much of its first line.
pub const OVERFLOW_LINE_CHARS: usize = 150;

/// The first line of the output of a call that the tool flagged as failed. Its
/// files tell why, so the summary, which repeats the reason, does not print.
pub const FAILED: &str = "[the tool reported an error]";

/// An error as the agent reads it in the mount or in the output of a command:
/// on one line, cut to 200 characters. The daemon log keeps the whole error.
pub fn error(text: &str) -> String {
    crate::error::clip(text)
}

/// What `tool call` prints of a result, which the daemon counts as
/// `stash.content.surfaced`. `dir` is the absolute path of the call folder,
/// which the folder lines and the line of a file that is not text name.
/// `files` are the files of the call, by their path in its folder
/// (`call_metadata.json`, `content/1.txt`), in folder order. `summary` is the
/// result's one-line summary ([`summary::of`]).
///
/// The folder and its files first, when the agent needs them: for a failure,
/// several files, a file that is not text, or a partial answer. Then what the
/// files do not tell: `summary` for a result with no file or for JSON that
/// reports a failure, and [`FAILED`] for a failure that the tool flagged, whose
/// files tell why. Then, for a partial answer, one note for each file that it
/// cuts or leaves out. Then the text of each file, with JSON in its shorter
/// view when it has one, when that is at most [`INLINE_LIMIT`] characters;
/// else each small file whole and a preview of each other one. A file that is
/// not text shows as one line with its size and path. Then a line for each JSON
/// answer that has more pages.
pub fn call_output(dir: &str, files: &[ShownFile], summary: &str, is_error: bool) -> String {
    call_output_unsaved(dir, files, summary, is_error, Unsaved::default())
}

/// One file of a tool call, as its output shows it.
#[derive(Clone, Copy, Debug)]
pub struct ShownFile<'a> {
    /// Its path in the folder of the call, such as `content/1.txt`, or its
    /// absolute path when that folder does not hold it.
    pub name: &'a str,
    pub bytes: &'a [u8],
    pub presentation: Presentation,
    /// The preview of its record, which a [`Presentation::Preview`] file
    /// prints.
    pub preview: &'a str,
    pub role: RecordRole,
}

impl<'a> ShownFile<'a> {
    /// A file of a `_tools_results/` folder ([`Presentation::Auto`]).
    pub fn generic(name: &'a str, bytes: &'a [u8], role: RecordRole) -> Self {
        ShownFile {
            name,
            bytes,
            presentation: Presentation::Auto,
            preview: "",
            role,
        }
    }
}

/// The files of a result that the mount did not save, by their name in the
/// folder, because each is larger than `max_file_bytes`, 25% of
/// `cache_max_bytes`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Unsaved<'a> {
    pub names: &'a [&'a str],
    pub max_file_bytes: usize,
}

/// [`call_output`] of a result whose `unsaved` files are not on disk: the
/// folder lines leave them out, a line for each says why, and no note tells
/// the agent to read one. A call whose files are not all
/// [`Presentation::Auto`] prints each file as its presentation says: whole,
/// as a line of its name and preview, or by its name.
pub fn call_output_unsaved(
    dir: &str,
    files: &[ShownFile],
    summary: &str,
    is_error: bool,
    unsaved: Unsaved,
) -> String {
    // A result that no file holds has no folder to open.
    let has_files = !files.is_empty();
    let generic = files
        .iter()
        .all(|file| file.presentation == Presentation::Auto);
    let (printed, not_printed) = split_printed(files, generic);
    let some_not_printed = !not_printed.is_empty();
    let lead = opening_line(summary, is_error, &printed) + &unsaved_lines(files, unsaved);
    let content = printed_content(dir, &printed, unsaved.names);
    // A call in the kind's own layout prints within one budget: the lead, the
    // note of a partial view, and the text of its inline files take what they
    // need first, and the lines that name the folder and its other files take
    // the rest.
    let folder_lines = if generic {
        generic_folder_lines(dir, files, &not_printed, unsaved.names)
    } else {
        let used = [&lead, &content.header, &content.body]
            .iter()
            .map(|text| text.chars().count())
            .sum::<usize>();
        let left = INLINE_LIMIT.saturating_sub(used);
        layout_folder_lines(dir, files, unsaved.names, left)
    };
    let needs_folder = has_files
        && (printed.is_empty()
            || is_error
            || printed.len() > 1
            || content.not_text
            || some_not_printed
            || !content.header.is_empty());
    let mut out = String::new();
    if needs_folder {
        out.push_str(&folder_lines);
    }
    out.push_str(&lead);
    out.push_str(&content.header);
    out.push_str(&content.body);
    out.push_str(&content.paging);
    out
}

/// The first line of a call: `summary` for a call that prints no file or for
/// JSON that reports a failure, or [`FAILED`] for a failure that the tool
/// flagged, whose files tell why; else nothing.
fn opening_line(summary: &str, is_error: bool, printed: &[(&str, &[u8])]) -> String {
    if printed.is_empty() || summary.starts_with(summary::POSSIBLE_ERROR) {
        format!("{summary}\n")
    } else if is_error {
        format!("{FAILED}\n")
    } else {
        String::new()
    }
}

/// One line for each content file that the mount did not save, whatever its
/// presentation.
fn unsaved_lines(files: &[ShownFile], unsaved: Unsaved) -> String {
    (files.iter())
        .filter(|file| file.role == RecordRole::Content && unsaved.names.contains(&file.name))
        .map(|file| {
            format!(
                "error: {} ({}) is larger than {} (25% of cache_max_bytes), so it was not saved\n",
                file.name,
                size(file.bytes.len()),
                size(unsaved.max_file_bytes)
            )
        })
        .collect()
}

/// What a call prints of the text of its printed files ([`printed_content`]).
struct PrintedContent {
    /// The note of a partial view, or empty.
    header: String,
    body: String,
    /// One line for each JSON answer that has more pages.
    paging: String,
    /// A file is not text, so it prints as one line with its path.
    not_text: bool,
}

/// The text of each of `printed`, with base64 data as a note and JSON in its
/// shorter view, each file under its name when there are several. When that
/// passes [`INLINE_LIMIT`], each small file whole and a preview of each other
/// one, under a note of the partial view. A file that is not text prints as
/// one line with its size and path, under `dir`, unless it is `unsaved`.
fn printed_content(dir: &str, printed: &[(&str, &[u8])], unsaved: &[&str]) -> PrintedContent {
    let names: Vec<&str> = printed.iter().map(|(name, _)| *name).collect();
    let mut not_text = false;
    let wholes: Vec<Cow<str>> = printed
        .iter()
        .map(|(name, bytes)| {
            let (text, is_text) = text_of(dir, name, bytes, !unsaved.contains(name));
            not_text |= !is_text;
            text
        })
        .collect();
    let wholes: Vec<&str> = wholes.iter().map(|text| text.as_ref()).collect();
    // The paging line reads these parts, because a long paging token can look
    // like base64 data, and the agent must get it whole.
    let whole_parts: Vec<Vec<Part>> = wholes.iter().map(|text| segments::parts(text)).collect();
    let noted: Vec<Option<String>> = whole_parts
        .iter()
        .map(|parts| blobs::noted(parts))
        .collect();
    let texts: Vec<&str> = wholes
        .iter()
        .zip(&noted)
        .map(|(whole, noted)| noted.as_deref().unwrap_or(whole))
        .collect();
    let parts: Vec<Vec<Part>> = noted
        .iter()
        .zip(&whole_parts)
        .map(|(noted, parts)| match noted {
            Some(noted) => segments::parts(noted),
            None => parts.clone(),
        })
        .collect();
    let mut body = String::new();
    for ((name, text), parts) in names.iter().zip(&texts).zip(&parts) {
        let shown = viewed(text, parts);
        let shown = shown.as_ref();
        // Each file of several gets its name, so two blocks do not read as one.
        if names.len() > 1 {
            body.push_str(&format!("{name}:\n"));
        }
        body.push_str(shown);
        if !shown.ends_with('\n') {
            body.push('\n');
        }
    }
    let mut header = String::new();
    if body.chars().count() > INLINE_LIMIT {
        let (cut, notes) = previews(&names, &texts, &wholes, &parts);
        body = cut;
        header = partial_header(&notes, unsaved);
    }
    PrintedContent {
        header,
        body,
        paging: paging_lines(&whole_parts),
        not_text,
    }
}

/// The files whose text a call prints: each [`RecordRole::Content`] file of a
/// `generic` call, or each [`Presentation::Inline`] one of another call; and
/// the names of the content files that this leaves out.
fn split_printed<'a>(
    files: &[ShownFile<'a>],
    generic: bool,
) -> (Vec<(&'a str, &'a [u8])>, Vec<&'a str>) {
    let content = files.iter().filter(|file| file.role == RecordRole::Content);
    let prints = |file: &&ShownFile| generic || file.presentation == Presentation::Inline;
    let printed = (content.clone().filter(prints))
        .map(|file| (file.name, file.bytes))
        .collect();
    let not_printed = content
        .filter(|file| !prints(file))
        .map(|file| file.name)
        .collect();
    (printed, not_printed)
}

/// The lines above the text of a call in the kind's own layout, in this order:
///
/// 1. the folder;
/// 2. one line with the name of each inline and reference file;
/// 3. one line for each preview file: its name and its preview, cut to
///    [`OVERFLOW_LINE_CHARS`].
///
/// They fit in `budget`, what the lead, the note of a partial view, and the
/// inline text leave of [`INLINE_LIMIT`]. When
/// the names do not fit, the reference files in a folder show as a count, such
/// as `nodes/ (50 files)`. When the preview lines do not fit, the rest show as
/// one line that counts them by folder.
fn layout_folder_lines(dir: &str, files: &[ShownFile], unsaved: &[&str], budget: usize) -> String {
    let saved = |file: &&ShownFile| !unsaved.contains(&file.name);
    let listed: Vec<&str> = (files.iter().filter(saved))
        .filter(|file| file.presentation != Presentation::Preview)
        .map(|file| file.name)
        .collect();
    let foldable: Vec<&str> = (files.iter())
        .filter(|file| file.presentation == Presentation::Reference)
        .map(|file| file.name)
        .collect();
    let mut names = names_line(&listed, &[]);
    if names.chars().count() > budget {
        names = names_line(&listed, &foldable);
    }
    let mut out = format!("  {dir}/\n");
    if !listed.is_empty() {
        out.push_str(&format!("  {names}\n"));
    }
    let mut spent = out.chars().count();
    let mut left_out: Vec<&str> = Vec::new();
    let previews = (files.iter().filter(saved))
        .filter(|file| file.presentation == Presentation::Preview)
        .map(|file| (file.name, file.preview));
    for (name, preview) in previews {
        let preview = preview.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = match preview.is_empty() {
            true => format!("  {name}\n"),
            false => format!("  {name}  {}\n", cut(&preview, OVERFLOW_LINE_CHARS)),
        };
        spent += line.chars().count();
        if !left_out.is_empty() || spent > budget {
            left_out.push(name);
            continue;
        }
        out.push_str(&line);
    }
    if !left_out.is_empty() {
        out.push_str(&format!(
            "  {} more files, not shown here, are in: {}\n",
            left_out.len(),
            counts_by_folder(&left_out).join("  ")
        ));
    }
    out
}

/// Each top folder of `names` with its count, such as `issues/ (412 files)`,
/// and the count of the names in no folder.
fn counts_by_folder(names: &[&str]) -> Vec<String> {
    let (folders, loose) = count_by_top_folder(names.iter().copied());
    let mut groups: Vec<String> = (folders.into_iter())
        .map(|(folder, count)| folder_count(folder, count))
        .collect();
    if !loose.is_empty() {
        groups.push(folder_count(".", loose.len()));
    }
    groups
}

/// The top folder of each of `names` that is in a folder, with its count, in
/// the order of its first name; and the names in no folder.
fn count_by_top_folder<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> (Vec<(&'a str, usize)>, Vec<&'a str>) {
    let mut folders: Vec<(&str, usize)> = Vec::new();
    let mut loose = Vec::new();
    for name in names {
        let Some((top, _)) = name.split_once('/') else {
            loose.push(name);
            continue;
        };
        match folders.iter_mut().find(|(folder, _)| *folder == top) {
            Some((_, count)) => *count += 1,
            None => folders.push((top, 1)),
        }
    }
    (folders, loose)
}

/// A top folder and its count, such as `nodes/ (50 files)`.
fn folder_count(folder: &str, count: usize) -> String {
    match count {
        1 => format!("{folder}/ (1 file)"),
        n => format!("{folder}/ ({n} files)"),
    }
}

/// The folder lines: the folder, then the name of each file that is on disk.
/// The files that do not print show as their top folder, once, with its
/// count, such as `nodes/ (50 files)`: a call can write many files, and each
/// name stays in the context of the agent.
fn generic_folder_lines(
    dir: &str,
    files: &[ShownFile],
    left_out: &[&str],
    unsaved: &[&str],
) -> String {
    let names: Vec<&str> = (files.iter())
        .map(|file| file.name)
        .filter(|name| !unsaved.contains(name))
        .collect();
    format!("  {dir}/\n  {}\n", names_line(&names, left_out))
}

/// `names` on one line, each by its name, except that each of `foldable`
/// shows only in the count of its top folder, after the names, and one in no
/// folder in the count of `./`.
fn names_line(names: &[&str], foldable: &[&str]) -> String {
    let folds = |name: &&str| foldable.contains(name);
    let folded: Vec<&str> = names.iter().copied().filter(folds).collect();
    let mut line: Vec<String> = (names.iter())
        .filter(|name| !folds(name))
        .map(|name| (*name).to_string())
        .collect();
    line.extend(counts_by_folder(&folded));
    line.join("  ")
}

/// One line for each JSON answer of `parts` that has more pages.
fn paging_lines(parts: &[Vec<Part>]) -> String {
    // `structured.json` and a text block often hold the same answer, so one
    // paging line can come twice.
    let mut more: Vec<String> = Vec::new();
    for part in parts.iter().flatten() {
        if let Part::Json { text, .. } = part
            && let Some(line) = preview::more_pages(text)
            && !more.contains(&line)
        {
            more.push(line);
        }
    }
    more.iter().map(|line| format!("{line}\n")).collect()
}

/// The text of a file as it prints when it fits: each JSON part that has a
/// shorter view in its view, and every other byte as it is.
fn viewed<'a>(text: &'a str, parts: &[Part<'a>]) -> Cow<'a, str> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for part in parts {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Json { text, .. } => match view::shorter(text) {
                Some(view) => {
                    changed = true;
                    out.push_str(&view);
                }
                None => out.push_str(text),
            },
        }
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// The text of a file, and whether it is text: else one line with its size and
/// its absolute path ([`as_text`]). An image says its type, and that the agent
/// can open the file to see it, when it is `saved`.
fn text_of<'a>(dir: &str, name: &str, bytes: &'a [u8], saved: bool) -> (Cow<'a, str>, bool) {
    if let Some(text) = as_text(bytes) {
        return (text, true);
    }
    let size = size(bytes.len());
    let line = match (image_type(bytes), saved) {
        (Some(kind), true) => format!("[{kind}, {size}: open {dir}/{name} to see it]"),
        (None, true) => format!("[{size} that is not text: {dir}/{name}]"),
        (Some(kind), false) => format!("[{kind}, {size}, not saved]"),
        (None, false) => format!("[{size} that is not text, not saved]"),
    };
    (Cow::Owned(line), false)
}

/// The most control characters outside colour codes, as a share of all, that a
/// text may have and still print: `1 / MAX_CONTROL`. Binary data that happens
/// to be UTF-8 has more.
const MAX_CONTROL: usize = 20;

/// `bytes` as text: UTF-8, without its terminal colour codes (`ESC [ … m`) and
/// other control characters, as a tool such as a browser prints them in an
/// error. `None` for data that is not UTF-8, or that is mostly control bytes.
fn as_text(bytes: &[u8]) -> Option<Cow<'_, str>> {
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.chars().any(is_not_text) {
        return Some(Cow::Borrowed(text));
    }
    let (mut out, mut removed) = (String::with_capacity(text.len()), 0);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if !is_not_text(c) {
            out.push(c);
            continue;
        }
        // A control sequence, such as a colour: `ESC [`, its parameters, and
        // one final letter. It is formatting, not data, so it does not count.
        if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        removed += 1;
    }
    (removed * MAX_CONTROL <= text.chars().count()).then_some(Cow::Owned(out))
}

/// Whether `c` is a control character other than a tab or a line end, which
/// the agent does not get.
fn is_not_text(c: char) -> bool {
    c.is_control() && !matches!(c, '\t' | '\n' | '\r')
}

/// The media type of an image that an agent's file reader shows, from the
/// file's first bytes.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        _ if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => Some("image/webp"),
        _ => None,
    }
}

/// `512 B`, `47.5 KiB`, or `100 MiB`: binary units, with one decimal.
pub fn size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let bytes = bytes as u128;
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut unit = 1u32;
    let mut size = 1024u128;
    while unit < 3 && bytes >= size * 1024 {
        unit += 1;
        size *= 1024;
    }
    let mut tenths = (bytes * 10 + size / 2) / size;
    // A value that rounds up to 1024 reads better in the next unit.
    if tenths >= 10_240 && unit < 3 {
        unit += 1;
        size *= 1024;
        tenths = (bytes * 10 + size / 2) / size;
    }
    let label = UNITS.get(unit as usize).copied().unwrap_or("GiB");
    match tenths % 10 {
        0 => format!("{} {label}", tenths / 10),
        fraction => format!("{}.{fraction} {label}", tenths / 10),
    }
}

/// The one note of a partial answer, under the folder lines: for each file that
/// it cuts, the share that the agent sees, the file's size, and how to read the
/// rest; then the files that it leaves out for room. A file that is `unsaved`
/// is not on disk, so its note says that the share is all of it.
fn partial_header(notes: &[(String, String)], unsaved: &[&str]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let lost = |name: &str| unsaved.contains(&name);
    let all_lost = notes.iter().all(|(name, _)| lost(name));
    let mut out = String::from(match (all_lost, notes.len()) {
        (true, _) => "[partial view, and the answer was not saved:",
        (false, 1) => "[partial view, the whole answer is in the folder above:",
        (false, _) => "[partial view, the whole answers are in the folder above:",
    });
    for (name, note) in notes {
        if lost(name) {
            let share = note
                .split_once("; ")
                .map_or(note.as_str(), |(share, _)| share);
            out.push_str(&format!(
                "\n  {name}: {share}; not saved, so this is all of it"
            ));
        } else {
            out.push_str(&format!("\n  {name}: {note}"));
        }
    }
    out.push_str("]\n");
    out
}

/// Characters of the partial header that are not a file's note: its first line
/// and its closing bracket.
const HEADER_LINE: usize = 64;

/// Over the limit: each small file whole and a preview of each other one,
/// while the output stays within `INLINE_LIMIT`; then the names of the files
/// that did not fit. A large file shares the room that is left, less the small
/// files after it, with the large files after it: JSON inside one string gets
/// the view of that JSON (`json_in_a_string`), other JSON fills its share
/// (`fit::fit`), and a file with no such JSON gets a card or its start
/// (`preview::of`). `texts` are the files with their base64 data noted, and
/// `wholes` are the files as they are, which each note counts. The notes, by
/// file name, go in the header: one for each file that is cut, then one for
/// the files that did not fit.
fn previews(
    names: &[&str],
    texts: &[&str],
    wholes: &[&str],
    parts: &[Vec<Part>],
) -> (String, Vec<(String, String)>) {
    let small = |text: &str| text.chars().count() <= SMALL_BLOCK;
    let limit = INLINE_LIMIT.saturating_sub(HEADER_LINE);
    let mut out = String::new();
    let mut notes: Vec<(String, String)> = Vec::new();
    let noted = |notes: &[(String, String)]| -> usize {
        notes
            .iter()
            .map(|(name, note)| name.chars().count() + note.chars().count() + 5)
            .sum()
    };
    let files = names.iter().zip(texts).zip(wholes).zip(parts);
    for (i, (((name, text), whole), parts)) in files.enumerate() {
        let mut part = String::new();
        if names.len() > 1 {
            part.push_str(&format!("{name}:\n"));
        }
        // A small block, such as a notice next to the data, prints whole.
        match small(text) {
            true => part.push_str(text.trim_end()),
            false => {
                let later = || names.iter().zip(texts).skip(i + 1);
                let large = later().filter(|(_, text)| !small(text)).count() + 1;
                // Each small file after this one prints as `name:`, its text,
                // and a line break.
                let reserved: usize = later()
                    .filter(|(_, text)| small(text))
                    .map(|(name, text)| name.chars().count() + text.chars().count() + 3)
                    .sum();
                // The note of this file goes in the header, with its name.
                let used = out.chars().count()
                    + noted(&notes)
                    + part.chars().count()
                    + name.chars().count()
                    + 6
                    + reserved;
                let room = (limit.saturating_sub(used) / large).min(FILL_LIMIT);
                let (shown, note) = json_in_a_string(text, whole, room)
                    .or_else(|| fit::fit(parts, whole, room, ""))
                    .unwrap_or_else(|| {
                        let (shown, note) = preview::of(text, whole, room);
                        (shown, Some(note))
                    });
                part.push_str(&shown);
                if let Some(note) = note {
                    notes.push((name.to_string(), note));
                }
            }
        }
        part.push('\n');
        if out.chars().count() + noted(&notes) + part.chars().count() > limit {
            notes.retain(|(noted, _)| noted != name);
            let rest = names.get(i..).unwrap_or_default();
            notes.push((
                "not shown for room".to_string(),
                preview::cut(&rest.join(", "), 500),
            ));
            break;
        }
        out.push_str(&part);
    }
    (out, notes)
}

/// The output for the JSON that a string of `text` holds
/// (`preview::json_inside`), in at most `room` characters: its view, else the
/// card of its records, then the members next to the string. It always has a
/// note, because the view leaves out part of the answer.
fn json_in_a_string(text: &str, whole: &str, room: usize) -> Option<(String, Option<String>)> {
    let preview::Inside { at, json, outside } = preview::json_inside(text)?;
    let outside = format!("\noutside the string: {}", preview::cut(&outside, 500));
    let search = preview::search_hint(&preview::in_string(&at, "."), None);
    let reserved = preview::note(whole, 0, &search).chars().count() + outside.chars().count();
    let parts = segments::parts(&json);
    if let Some((shown, note)) = fit::fit(&parts, whole, room.saturating_sub(reserved), &at) {
        let note = note.unwrap_or_else(|| preview::note(whole, shown.chars().count(), &search));
        return Some((format!("{}{outside}", shown.trim_end()), Some(note)));
    }
    let (card, note) = preview::card_of(&view::minify(&json), whole, &at)?;
    Some((format!("{card}{outside}"), Some(note)))
}

/// What a search listing shows of one hit's preview.
#[derive(Debug, PartialEq, Eq)]
pub enum ShownPreview<'a> {
    /// The whole preview, while the budget lasts.
    Whole(&'a str),
    /// The first line of the preview, once the budget is spent.
    FirstLine(String),
}

impl ShownPreview<'_> {
    pub fn text(&self) -> &str {
        match self {
            ShownPreview::Whole(text) => text,
            ShownPreview::FirstLine(line) => line,
        }
    }
}

/// What a search listing shows of each preview, in rank order over every
/// `--path`: whole until [`LISTING_BUDGET_CHARS`] is spent, then the first line
/// of each later hit. A preview that is shown is never cut in the middle.
pub fn budget_previews<'a>(previews: impl IntoIterator<Item = &'a str>) -> Vec<ShownPreview<'a>> {
    let mut used = 0;
    let mut spent = false;
    previews
        .into_iter()
        .map(|preview| {
            let length = preview.chars().count();
            // A blank preview has nothing to cut.
            if preview.trim().is_empty() || (!spent && used + length <= LISTING_BUDGET_CHARS) {
                used += length;
                ShownPreview::Whole(preview)
            } else {
                spent = true;
                ShownPreview::FirstLine(first_line(preview))
            }
        })
        .collect()
}

/// The first line of `preview` that is not blank, cut to
/// [`OVERFLOW_LINE_CHARS`].
fn first_line(preview: &str) -> String {
    let line = preview
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(OVERFLOW_LINE_CHARS) {
        Some((cut, _)) => format!("{}…", line.split_at(cut).0),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests;
