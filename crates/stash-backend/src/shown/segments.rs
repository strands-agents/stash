//! A text result as parts: plain text, and each JSON object or array that
//! fills whole lines. A JSON part is viewed or cut as JSON, and the text around
//! it, such as `3 rows returned:`, stays as it is. The lines of a code fence are
//! text, because a fence says that they are verbatim, as in a document.

use serde::de::IgnoredAny;

/// The most lines that are tried as the start of JSON in one text, so that a
/// text of thousands of lines that begin with `{` or `[` stays fast.
const MAX_TRIES: usize = 100;

/// What a try at one line found.
enum Tried {
    /// JSON of this many bytes, with only whitespace after it on its line.
    Json(usize),
    Not,
    /// A valid start of JSON that the text ends in. Each later line is inside
    /// it, so no later try finds JSON of its own.
    Unfinished,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Part<'a> {
    Text(&'a str),
    /// One JSON object or array, and the lines of the text that it fills,
    /// counted from 1.
    Json {
        text: &'a str,
        first_line: usize,
        last_line: usize,
    },
}

/// The parts of `text`, in order. A JSON part starts a line, after any
/// indent, and ends its last line: strict JSON, and only whitespace after it.
pub(super) fn parts(text: &str) -> Vec<Part<'_>> {
    scan(text).0
}

/// The parts of `text`, and the bytes that the tries parsed which found JSON or
/// ran to the end of the text.
fn scan(text: &str) -> (Vec<Part<'_>>, usize) {
    let mut parts = Vec::new();
    let (mut from, mut resume, mut offset, mut tries, mut parsed) = (0, 0, 0, 0, 0);
    let mut fence = None;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        if let Some(marker) = fence_of(line) {
            fence = match fence {
                None => Some(marker),
                Some(open) if closes(open, marker, line) => None,
                open => open,
            };
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if fence.is_some()
            || start < resume
            || tries >= MAX_TRIES
            || !matches!(line.as_bytes().get(indent), Some(b'{' | b'['))
        {
            continue;
        }
        tries += 1;
        let begin = start + indent;
        let len = match text.get(begin..).map_or(Tried::Not, json_len) {
            Tried::Json(len) => len,
            Tried::Not => continue,
            Tried::Unfinished => {
                parsed += text.len() - begin;
                break;
            }
        };
        parsed += len;
        let end = begin + len;
        let (Some(before), Some(json)) = (text.get(from..begin), text.get(begin..end)) else {
            continue;
        };
        if !before.is_empty() {
            parts.push(Part::Text(before));
        }
        parts.push(Part::Json {
            text: json,
            first_line: n + 1,
            last_line: n + 1 + json.matches('\n').count(),
        });
        (from, resume) = (end, end);
    }
    if let Some(rest) = text.get(from..).filter(|rest| !rest.is_empty()) {
        parts.push(Part::Text(rest));
    }
    (parts, parsed)
}

/// The line without its indent and the list or quote marks that start it
/// (`- `, `1. `, `> `), where a code fence can begin.
fn content(line: &str) -> &str {
    let mut rest = line.trim_start();
    loop {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let after = match digits {
            0 => rest.strip_prefix(['-', '*', '+', '>']),
            _ => rest
                .get(digits..)
                .and_then(|rest| rest.strip_prefix(['.', ')'])),
        };
        match after.filter(|after| after.starts_with(' ')) {
            Some(after) => rest = after.trim_start(),
            None => return rest,
        }
    }
}

/// The character and the length of the run of `` ` `` or `~` that starts the
/// line, when it has at least three: the fence of a code block. The text after
/// a run of `` ` `` has no `` ` ``, or the line is inline code.
fn fence_of(line: &str) -> Option<(char, usize)> {
    let line = content(line);
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = line.chars().take_while(|c| *c == mark).count();
    let inline = mark == '`' && line.get(run..)?.contains('`');
    (run >= 3 && !inline).then_some((mark, run))
}

/// Whether `line`, a fence of `marker`, ends the code block that `open` began:
/// the same character, at least as long, and nothing else on the line.
fn closes(open: (char, usize), marker: (char, usize), line: &str) -> bool {
    marker.0 == open.0
        && marker.1 >= open.1
        && content(line).trim_end().chars().all(|c| c == open.0)
}

/// The JSON that `rest` starts with, when the rest of its last line is blank.
fn json_len(rest: &str) -> Tried {
    let mut values = serde_json::Deserializer::from_str(rest).into_iter::<IgnoredAny>();
    match values.next() {
        Some(Ok(_)) => {}
        Some(Err(error)) if error.is_eof() => return Tried::Unfinished,
        _ => return Tried::Not,
    }
    let end = values.byte_offset();
    let blank = rest
        .get(end..)
        .and_then(|tail| tail.split('\n').next())
        .is_some_and(|line| line.trim().is_empty());
    if blank { Tried::Json(end) } else { Tried::Not }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str, first_line: usize, last_line: usize) -> Part<'_> {
        Part::Json {
            text,
            first_line,
            last_line,
        }
    }

    #[test]
    fn a_text_with_no_json_is_one_part_and_pure_json_is_one_part() {
        assert_eq!(parts("hello\nworld\n"), [Part::Text("hello\nworld\n")]);
        assert_eq!(parts(r#"{"a": 1}"#), [json(r#"{"a": 1}"#, 1, 1)]);
        assert_eq!(parts(""), []);
    }

    #[test]
    fn json_after_a_title_and_before_notes_is_found_with_its_lines() {
        let text = "3 rows returned:\n[\n  {\"a\": 1}\n]\nnotes\n";

        assert_eq!(
            parts(text),
            [
                Part::Text("3 rows returned:\n"),
                json("[\n  {\"a\": 1}\n]", 2, 4),
                Part::Text("\nnotes\n"),
            ]
        );
    }

    #[test]
    fn several_json_parts_and_json_lines_are_each_found() {
        let text = "{\"a\":1}\n{\"b\":2}\n\nmiddle\n[1,2]";

        let found: Vec<&str> = parts(text)
            .into_iter()
            .filter_map(|part| match part {
                Part::Json { text, .. } => Some(text),
                Part::Text(_) => None,
            })
            .collect();

        assert_eq!(found, ["{\"a\":1}", "{\"b\":2}", "[1,2]"]);
    }

    #[test]
    fn text_that_looks_like_json_but_is_not_stays_text() {
        for text in [
            "[1] first item",
            "[link](https://x.example)",
            "{not json}",
            "[1, 2,]",
            "{\"a\": 1} and then text",
            "[1, 2",
        ] {
            assert_eq!(parts(text), [Part::Text(text)], "{text}");
        }
    }

    #[test]
    fn a_text_that_ends_inside_json_is_text_and_ends_the_tries() {
        let text = "[\n".repeat(100) + &"1,\n".repeat(100_000);

        let (found, parsed) = scan(&text);

        assert_eq!(found, [Part::Text(&text)]);
        assert!(
            parsed <= text.len(),
            "{parsed} bytes parsed of {}",
            text.len()
        );
    }

    #[test]
    fn the_lines_of_a_code_fence_are_text_and_the_json_after_it_is_found() {
        let json = "{\n  \"a\": 1\n}";
        for fence in ["```", "```json", "~~~", "  ```"] {
            let close = fence
                .trim_start()
                .chars()
                .next()
                .unwrap()
                .to_string()
                .repeat(3);
            let text = format!("Example:\n{fence}\n{json}\n{close}\n\n{json}\n");

            let found: Vec<&str> = parts(&text)
                .into_iter()
                .filter_map(|part| match part {
                    Part::Json { text, .. } => Some(text),
                    Part::Text(_) => None,
                })
                .collect();

            assert_eq!(
                found,
                [json],
                "only the JSON after the {fence:?} fence: {text}"
            );
        }
    }

    #[test]
    fn a_fence_in_a_list_item_or_a_quote_is_a_fence_and_inline_code_is_not() {
        let json = "{\"b\": 2}";
        let found = |text: &str| -> Vec<String> {
            parts(text)
                .into_iter()
                .filter_map(|part| match part {
                    Part::Json { text, .. } => Some(text.to_string()),
                    Part::Text(_) => None,
                })
                .collect()
        };

        for open in ["- ```json", "1. ```bash", "> ```", "* ~~~"] {
            let fenced = format!(
                "{open}\n{{\"a\": 1}}\n{}\n{json}\n",
                if open.contains('~') { "~~~" } else { "```" }
            );
            assert_eq!(found(&fenced), [json], "{open}: {fenced}");
        }
        assert_eq!(
            found("```jq .``` searches the file.\n{\"a\": [1, 2, 3]}\n"),
            ["{\"a\": [1, 2, 3]}"],
            "a line of inline code opens no fence"
        );
    }

    #[test]
    fn a_fence_ends_with_a_fence_as_long_as_it_and_nothing_after_it() {
        let found = |text: &str| {
            parts(text)
                .iter()
                .filter(|part| matches!(part, Part::Json { .. }))
                .count()
        };

        let first_lines = |text: &str| -> Vec<usize> {
            parts(text)
                .iter()
                .filter_map(|part| match part {
                    Part::Json { first_line, .. } => Some(*first_line),
                    Part::Text(_) => None,
                })
                .collect()
        };
        assert_eq!(
            first_lines("```\n[1, 2]\n```json\n[1, 2]\n```\n[1, 2]"),
            [6],
            "an info string does not close a fence: only the last line is JSON"
        );
        assert_eq!(
            found("```\n[1, 2]\n```  \n[3, 4]"),
            1,
            "spaces after a closing fence are fine"
        );

        let json = "[1, 2]";
        let inner = format!("````\n```\n{json}\n```\n{json}\n````\n{json}");
        let unclosed = format!("```\n{json}\n");

        let found = |text: &str| {
            parts(text)
                .iter()
                .filter(|part| matches!(part, Part::Json { .. }))
                .count()
        };

        assert_eq!(
            found(&inner),
            1,
            "a shorter fence inside a longer one does not end it"
        );
        assert_eq!(
            found(&unclosed),
            0,
            "a fence that is not closed runs to the end"
        );
    }

    #[test]
    fn only_a_bounded_number_of_lines_are_tried() {
        let text = "[x\n".repeat(MAX_TRIES * 3) + "[1,2,3]\n";

        assert!(
            parts(&text)
                .iter()
                .all(|part| matches!(part, Part::Text(_)))
        );
    }
}
