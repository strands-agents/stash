//! What `tool call` prints for a result that is too long to print whole, when
//! its JSON has tables: the view of the JSON, with rows cut from its largest
//! tables until it fills the room, and a note for the header that says what it
//! left out and how to read the rest. A JSON that fills its file, and that the view
//! could show less than a third of, starts with the card of its records
//! (`preview::Hints::card`), which describes all of them, and the rows fill the
//! rest of the room.

use super::preview::{Hints, note};
use super::segments::Part;
use super::view::Built;
use super::view::minify;

/// The most characters of text around the JSON, such as a title and notes,
/// that the output keeps. With more, the text is the larger part of the answer.
const MAX_AROUND: usize = 800;

/// The most tries to make the output fit `room`, with its note.
const TRIES: usize = 3;

/// The view must show at least this part of itself, as `1 / MIN_SHARE`. Below
/// that, the first rows are a small sample, and the card goes before them.
const MIN_SHARE: usize = 3;

/// The output for the one JSON part of `parts`, in at most `room` characters
/// with its note: the text before it, its view, and the text after it, as they
/// are, and the note for the header when rows were cut. `text` is the whole
/// answer as its file holds it, which the note counts; `parts` are its parts,
/// with any base64 data noted, and `at` is the jq path of the string of the
/// answer that holds them, or empty (`preview::in_string`). `None` when there
/// is no one JSON part, or its JSON has no tables, or the output does not fit.
pub(super) fn fit(
    parts: &[Part],
    text: &str,
    room: usize,
    at: &str,
) -> Option<(String, Option<String>)> {
    let (mut before, mut after, mut found) = ("", "", None);
    for part in parts {
        match part {
            Part::Json {
                text,
                first_line,
                last_line,
            } => {
                if found.replace((*text, *first_line, *last_line)).is_some() {
                    return None;
                }
            }
            Part::Text(text) if found.is_some() => after = text,
            Part::Text(text) => before = text,
        }
    }
    let (json, first_line, last_line) = found?;
    let around = before.chars().count() + after.chars().count();
    if around > MAX_AROUND {
        return None;
    }
    let fills_file = before.trim().is_empty() && after.trim().is_empty();
    let lines = (!fills_file).then_some((first_line, last_line));
    let compact = minify(json);
    let hints = Hints::of(&compact, lines, at);
    let search = &hints.search;
    let reserved = note(text, 0, search).chars().count();
    let mut budget = room.checked_sub(around + reserved)?;
    let built = Built::of_minified(&compact)?;
    let first = built.within(budget)?;
    let lead = if fills_file && first.cut && first.view.chars().count() * MIN_SHARE < first.whole {
        format!("{}\n", hints.card()?)
    } else {
        String::new()
    };
    budget = budget.checked_sub(lead.chars().count())?;
    for _ in 0..TRIES {
        let within = built.within(budget)?;
        let out = format!("{before}{lead}{}{after}", within.view);
        if !within.cut {
            return (out.chars().count() <= room).then_some((out, None));
        }
        let shown = lead.chars().count() + within.view.chars().count() + around;
        let note = note(text, shown, search);
        let length = out.chars().count() + note.chars().count();
        if length <= room {
            return Some((out, Some(note)));
        }
        budget = budget.checked_sub(length - room)?;
    }
    None
}
