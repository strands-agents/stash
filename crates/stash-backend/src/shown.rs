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

use crate::tool_result::METADATA_FILE;

/// The most characters of a result's text that `tool call` prints.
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
/// `files` are the files of the folder, by their path in it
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
pub fn call_output(dir: &str, files: &[(&str, &[u8])], summary: &str, is_error: bool) -> String {
    call_output_unsaved(dir, files, summary, is_error, Unsaved::default())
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
/// the agent to read one.
pub fn call_output_unsaved(
    dir: &str,
    files: &[(&str, &[u8])],
    summary: &str,
    is_error: bool,
    unsaved: Unsaved,
) -> String {
    // A result that no file holds has no folder to open.
    let has_files = !files.is_empty();
    let listing = format!(
        "  {dir}/\n  {}\n",
        files
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| !unsaved.names.contains(name))
            .collect::<Vec<_>>()
            .join("  ")
    );
    let files: Vec<&(&str, &[u8])> = files
        .iter()
        .filter(|(name, _)| *name != METADATA_FILE)
        .collect();
    let mut lead = String::new();
    if files.is_empty() || summary.starts_with(summary::POSSIBLE_ERROR) {
        lead.push_str(summary);
        lead.push('\n');
    } else if is_error {
        lead.push_str(FAILED);
        lead.push('\n');
    }
    for (name, bytes) in files
        .iter()
        .filter(|(name, _)| unsaved.names.contains(name))
    {
        lead.push_str(&format!(
            "error: {name} ({}) is larger than {} (25% of cache_max_bytes), so it was not saved\n",
            size(bytes.len()),
            size(unsaved.max_file_bytes)
        ));
    }
    let names: Vec<&str> = files.iter().map(|(name, _)| *name).collect();
    let mut not_text = false;
    let wholes: Vec<Cow<str>> = files
        .iter()
        .map(|(name, bytes)| {
            let (text, is_text) = text_of(dir, name, bytes, !unsaved.names.contains(name));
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
        header = partial_header(&notes, unsaved.names);
    }
    let needs_folder = has_files
        && (files.is_empty() || is_error || names.len() > 1 || not_text || !header.is_empty());
    let mut out = String::new();
    if needs_folder {
        out.push_str(&listing);
    }
    out.push_str(&lead);
    out.push_str(&header);
    out.push_str(&body);
    out.push_str(&paging_lines(&whole_parts));
    out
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
