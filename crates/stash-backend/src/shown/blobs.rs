//! A long base64 string inside the JSON of a result, such as the content of a
//! file, as a short note. The agent cannot read the encoded bytes, and they
//! would fill the output. The file of the result keeps them.
//!
//! ```text
//! {"name":"report.pdf","content":"JVBERi0xLjQK…"}
//! {"name":"report.pdf","content":"[application/pdf base64, 45 KiB, not shown: the file of the result has it]"}
//! ```

use super::segments::Part;

/// The fewest characters of a string that is read as base64 data. A shorter
/// string, such as an ID or a hash, costs little and can be a value that the
/// agent uses.
const MIN_CHARS: usize = 1_000;

/// The text of `parts` with each long base64 string in its JSON parts written
/// as a note, or `None` when it has none. Every other byte stays as it is, so
/// the JSON stays valid and keeps its lines.
pub(super) fn noted(parts: &[Part]) -> Option<String> {
    let mut out = String::new();
    let mut changed = false;
    for part in parts {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Json { text, .. } => match strings_noted(text) {
                Some(json) => {
                    changed = true;
                    out.push_str(&json);
                }
                None => out.push_str(text),
            },
        }
    }
    changed.then_some(out)
}

/// `json` with each string of base64 data as a note, or `None` when it has
/// none.
fn strings_noted(json: &str) -> Option<String> {
    let mut out = String::new();
    let mut copied = 0;
    let (mut start, mut escaped) = (None, false);
    for (i, byte) in json.bytes().enumerate() {
        let Some(open) = start else {
            if byte == b'"' {
                start = Some(i);
            }
            continue;
        };
        match (escaped, byte) {
            (true, _) => escaped = false,
            (false, b'\\') => escaped = true,
            (false, b'"') => {
                start = None;
                if let Some(content) = json.get(open + 1..i)
                    && let Some(note) = note(content)
                {
                    out.push_str(json.get(copied..=open)?);
                    out.push_str(&note);
                    copied = i;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(json.get(copied..)?);
    Some(out)
}

/// The note of the content of a JSON string, when it is base64 data: at least
/// [`MIN_CHARS`] characters of the base64 alphabet, either one, with the line
/// breaks and the `\/` that JSON may escape, after an optional
/// `data:<type>;base64,` prefix. The characters must mix upper case, lower
/// case, and digits, as encoded bytes do, so that a run of one letter, or
/// lower-case hex, stays as it is.
fn note(content: &str) -> Option<String> {
    if content.len() < MIN_CHARS {
        return None;
    }
    let (kind, data) = match content.strip_prefix("data:") {
        Some(rest) => {
            let (kind, data) = rest.split_once(";base64,")?;
            (Some(kind), data)
        }
        None => (None, content),
    };
    let mut bytes = data.bytes();
    let (mut chars, mut upper, mut lower, mut digit) = (0, false, false, false);
    while let Some(byte) = bytes.next() {
        match byte {
            b'A'..=b'Z' => upper = true,
            b'a'..=b'z' => lower = true,
            b'0'..=b'9' => digit = true,
            b'+' | b'/' | b'-' | b'_' | b'=' => {}
            b'\\' if matches!(bytes.next(), Some(b'n' | b'r' | b'/')) => continue,
            _ => return None,
        }
        chars += 1;
    }
    if chars < MIN_CHARS || !(upper && lower && digit) {
        return None;
    }
    let size = super::size(chars / 4 * 3);
    Some(match kind.filter(|kind| !kind.is_empty()) {
        Some(kind) => format!("[{kind} base64, {size}, not shown: the file of the result has it]"),
        None => format!("[base64 data, {size}, not shown: the file of the result has it]"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shown::segments;

    fn noted_text(text: &str) -> Option<String> {
        noted(&segments::parts(text))
    }

    const DATA: &str = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=";

    fn long(times: usize) -> String {
        DATA.repeat(times)
    }

    #[test]
    fn a_long_base64_string_in_json_is_a_note_and_the_rest_stays_as_it_is() {
        let json = format!(
            "{{\n  \"name\": \"report.pdf\",\n  \"content\": \"{}\",\n  \"pages\": 12\n}}",
            long(100)
        );

        let noted = noted_text(&json).unwrap();

        assert_eq!(
            noted,
            "{\n  \"name\": \"report.pdf\",\n  \"content\": \"[base64 data, 2.6 KiB, not shown: \
             the file of the result has it]\",\n  \"pages\": 12\n}"
        );
        assert!(serde_json::from_str::<serde_json::Value>(&noted).is_ok());
    }

    #[test]
    fn a_data_url_names_its_type_and_escaped_line_breaks_are_base64_too() {
        let json = format!(
            "[{{\"image\":\"data:image/png;base64,{}\\n{}\"}}]",
            long(30),
            long(30)
        );

        let noted = noted_text(&json).unwrap();

        assert!(
            noted.contains(
                "\"[image/png base64, 1.6 KiB, not shown: the file of the result has it]\""
            ),
            "{noted}"
        );
    }

    #[test]
    fn short_strings_text_and_strings_outside_json_stay_as_they_are() {
        let id = long(1);
        let prose = "word ".repeat(400);
        let json = format!("{{\"id\":\"{id}\",\"body\":\"{prose}\"}}");
        let outside = format!("{}\n", long(100));

        assert_eq!(
            noted_text(&json),
            None,
            "an ID is short, and prose has spaces"
        );
        let filler = format!(
            "{{\"s\":\"{}\",\"hex\":\"{}\"}}",
            "x".repeat(2_000),
            "0f".repeat(1_000)
        );
        assert_eq!(
            noted_text(&filler),
            None,
            "one letter, or lower-case hex, is not encoded data"
        );
        assert_eq!(
            noted_text(&outside),
            None,
            "only strings inside JSON are read"
        );
    }
}
