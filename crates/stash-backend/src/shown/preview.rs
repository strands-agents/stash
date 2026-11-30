//! What `tool call` prints for a result too long to print: for a JSON list of
//! records, a card that describes all of them (every field, and its values
//! with their counts or its range); for any other text, its start. Each comes
//! with a note for the header: the share shown, the size, and how to read the
//! rest.

use std::borrow::Cow;
use std::collections::HashMap;

use super::view::{MIN_KEYED, minify, split_array, split_object, unwrap};

/// About the most characters of a card's field lines, or of a text's start.
const BUDGET: usize = 2_000;

/// The room that the tests give a preview: the size of a card.
#[cfg(test)]
const SMALL_ROOM: usize = 2_500;

/// About the most characters of the preview of a long text, such as a page or a
/// document. A table of records fills the room of its file, because more rows
/// hold more answers; more of a page mostly adds to the context that each later
/// model call reads, and the agent searches the file for the part it needs.
const TEXT_ROOM: usize = 5_000;

/// The most values with their counts that a field line lists.
const MAX_COUNTED: usize = 5;

/// The preview of a long answer, in about `room` characters, and its note for
/// the header: a card of a JSON list is as long as it needs, and any other text
/// shows its start, in at most [`TEXT_ROOM`] characters. `whole` is the answer
/// that the note counts, as the file holds it; `text` can be shorter, with its
/// base64 data noted.
pub fn of(text: &str, whole: &str, room: usize) -> (String, String) {
    let compact = minify(text);
    let json = serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
    let inside = json.then(|| text_inside(&compact)).flatten();
    // A string that holds most of the answer is its content, so it gets the
    // preview over a card of the small records next to it.
    if json
        && inside.is_none()
        && let Some(card) = card_of(&compact, whole, "")
    {
        return card;
    }
    let (body, at, hint) = match &inside {
        Some((path, inner)) => (
            inner.as_str(),
            format!(" in {path}"),
            format!("read {path} with jq -r, then a part with sed -n 'FROM,TOp'"),
        ),
        None if whole.lines().count() <= 1 => (
            text,
            String::new(),
            "read a part with cut -c FROM-TO, or search it with grep -o".to_string(),
        ),
        None => (
            text,
            String::new(),
            "read a part with sed -n 'FROM,TOp', or search it with grep -n".to_string(),
        ),
    };
    let header = format!("[preview: {} lines of text{at}]\n", body.lines().count());
    let reserved = header.chars().count() + note(whole, 0, &hint).chars().count();
    let start = room.min(TEXT_ROOM).saturating_sub(reserved + 2).max(BUDGET);
    let preview = document(body, start);
    let shown = preview.chars().count();
    (format!("{header}{preview}"), note(whole, shown, &hint))
}

/// The card of the records in minified JSON, with its note. `at` is the jq
/// path of the string that holds the JSON, or empty ([`in_string`]).
pub(super) fn card_of(compact: &str, whole: &str, at: &str) -> Option<(String, String)> {
    let found = records_in(compact, at)?;
    let card = card(&found)?;
    let shown = card.chars().count();
    let note = note(whole, shown, &search_hint(&found.path, None));
    Some((card, note))
}

/// The note of a partial answer: what share of `whole` the agent sees, its
/// size, and how to read the rest.
pub(super) fn note(whole: &str, shown: usize, hint: &str) -> String {
    let percent = (shown * 100)
        .checked_div(whole.chars().count())
        .unwrap_or(0)
        .clamp(1, 99);
    format!("{percent}% of {}; {hint}", super::size(whole.len()))
}

/// How to search the JSON at `path` of the whole answer: with `jq`, after
/// `sed` when the JSON is lines `first` to `last` of the file.
pub(super) fn search_hint(path: &str, lines: Option<(usize, usize)>) -> String {
    let at = match path.trim_end_matches('.') {
        "" => "it".to_string(),
        path => path.to_string(),
    };
    match lines {
        None => format!("search {at} with jq"),
        Some((first, last)) => format!("search {at} with jq, after sed -n '{first},{last}p'"),
    }
}

/// What a cut view of minified JSON says about the whole answer: how to
/// search it, and the card of its records, when it has records that a card
/// describes. Each is made from one reading of the JSON.
pub(super) struct Hints<'a> {
    found: Option<Found<'a>>,
    pub search: String,
}

impl<'a> Hints<'a> {
    /// The hints of `compact`; `lines` are the lines of the file that the JSON
    /// fills, when it is not the whole file, and `at` is the jq path of the
    /// string that holds the JSON, or empty ([`in_string`]).
    pub fn of(compact: &'a str, lines: Option<(usize, usize)>, at: &str) -> Hints<'a> {
        let found = records_in(compact, at);
        let path = found
            .as_ref()
            .map_or_else(|| in_string(at, "."), |found| found.path.clone());
        let search = search_hint(&path, lines);
        Hints { found, search }
    }

    pub fn card(&self) -> Option<String> {
        card(self.found.as_ref()?)
    }
}

/// The most characters of a document's heading outline.
const OUTLINE: usize = 1_200;

/// A long text as an agent can find its way in it: its markdown headings with
/// their line numbers, when it has at least three, then its start.
fn document(text: &str, budget: usize) -> String {
    let headings: Vec<String> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| is_heading(line))
        .map(|(i, line)| format!("  {}: {}", i + 1, cut(line, 100)))
        .collect();
    if headings.len() < 3 {
        return head(text, budget);
    }
    let mut out = String::from("outline (line: heading):");
    let mut shown = 0;
    for heading in &headings {
        if out.len() + heading.len() > OUTLINE {
            break;
        }
        out.push('\n');
        out.push_str(heading);
        shown += 1;
    }
    if shown < headings.len() {
        out.push_str(&format!(
            "\n  … and {} more headings",
            headings.len() - shown
        ));
    }
    let start = head(text, budget.saturating_sub(out.len()).max(300));
    format!("{out}\nstart:\n{start}")
}

/// Whether a line is a markdown heading: one to six `#`, then a space.
fn is_heading(line: &str) -> bool {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes) && line.chars().nth(hashes) == Some(' ')
}

/// The string value that holds most of a JSON answer, such as a document in
/// `{"markdown": "..."}`, decoded, with its `jq` path. A control character that
/// the JSON escaped, other than a tab or a line end, becomes `\u{fffd}`. The
/// string is a member of the top-level object, or one level down, inside any
/// one-member wrapper objects.
fn text_inside(json: &str) -> Option<(String, String)> {
    let (path, raw) = string_inside(json)?;
    let text = serde_json::from_str::<String>(raw)
        .ok()?
        .replace(super::is_not_text, "\u{fffd}");
    Some((path, text))
}

/// A JSON object or array that a string value of a JSON answer holds.
pub(super) struct Inside {
    /// The jq path of the string.
    pub at: String,
    /// The JSON that the string holds.
    pub json: String,
    /// The minified answer, with the string as its size.
    pub outside: String,
}

/// The JSON object or array that a string value of the JSON `text` holds,
/// when the string holds most of the answer ([`string_inside`]). A list of one
/// object is looked into, because awslabs.aws-api-mcp-server answers
/// `[{"response":{"as_json":"{…}"},…}]`.
pub(super) fn json_inside(text: &str) -> Option<Inside> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    let compact = minify(text);
    let (at, json) = match split_array(&compact).as_deref() {
        Some([only]) => (".[0]", *only),
        _ => ("", compact.as_str()),
    };
    let (path, raw) = string_inside(json)?;
    let inner = serde_json::from_str::<String>(raw).ok()?;
    if !inner.trim_start().starts_with(['{', '['])
        || serde_json::from_str::<serde::de::IgnoredAny>(&inner).is_err()
    {
        return None;
    }
    let outside = compact.replacen(raw, &format!("‹{} chars›", raw.chars().count()), 1);
    Some(Inside {
        at: format!("{at}{path}"),
        json: inner,
        outside,
    })
}

/// The jq path of `path` in the JSON that the string at `at` holds, as
/// `.body | fromjson | .items`; `path` when `at` is empty.
pub(super) fn in_string(at: &str, path: &str) -> String {
    match (at, path.trim_end_matches('.')) {
        ("", _) => path.to_string(),
        (at, "") => format!("{at} | fromjson"),
        (at, path) => format!("{at} | fromjson | {path}"),
    }
}

/// The string value that holds most of the minified JSON `json`, as its JSON
/// text, with its `jq` path, as [`text_inside`] finds it.
fn string_inside(json: &str) -> Option<(String, &str)> {
    let (wrappers, inner) = unwrap(json);
    let prefix: String = wrappers.iter().map(|key| jq_path(key)).collect();
    let mut best: Option<(String, &str)> = None;
    for (key, value) in split_object(inner)? {
        let mut candidates = vec![(jq_path(key), value)];
        if value.starts_with('{') {
            for (inner_key, inner_value) in split_object(value).unwrap_or_default() {
                candidates.push((
                    format!("{}{}", jq_path(key), jq_path(inner_key)),
                    inner_value,
                ));
            }
        }
        for (path, value) in candidates {
            if value.starts_with('"') && best.as_ref().is_none_or(|(_, b)| value.len() > b.len()) {
                best = Some((path, value));
            }
        }
    }
    let (path, raw) = best?;
    if raw.len() * 2 < json.len() {
        return None;
    }
    Some((format!("{prefix}{path}"), raw))
}

/// The keys, lower-case with `_` and `-` removed, that say a JSON answer has
/// more pages, as an API's paging fields name it.
const MORE_KEYS: [&str; 10] = [
    "nexttoken",
    "nextpagetoken",
    "nextcursor",
    "nextpage",
    "nextlink",
    "nextmarker",
    "continuationtoken",
    "hasmore",
    "hasnextpage",
    "moreresults",
];

/// The line that tells the agent a JSON answer has more pages, and the value
/// to call again with, when a paging field at its top, or one level down,
/// holds a token or `true`. Stash does not fetch the pages itself, because
/// a call can change data.
pub fn more_pages(json: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(json).ok()?;
    let compact = minify(json);
    let (_, inner) = unwrap(&compact);
    let members = split_object(inner)?;
    let nested = members
        .iter()
        .filter(|(_, value)| value.starts_with('{'))
        .filter_map(|(_, value)| split_object(value));
    let found = members
        .iter()
        .copied()
        .chain(nested.flatten())
        .find(|(key, value)| {
            let name: String = key
                .trim_matches('"')
                .chars()
                .filter(|c| !matches!(c, '_' | '-'))
                .collect::<String>()
                .to_ascii_lowercase();
            MORE_KEYS.contains(&name.as_str()) && !matches!(*value, "null" | "false" | "\"\"" | "0")
        })?;
    let (key, value) = found;
    Some(format!(
        "[this answer has more pages: {key} is {}. To get the next page, \
         call the tool again with that value.]",
        value
    ))
}

/// The start of `text`: whole lines while they fit in `budget` characters,
/// and at least the start of the first line.
fn head(text: &str, budget: usize) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if out.chars().count() + line.chars().count() > budget {
            if out.is_empty() {
                out = line.chars().take(budget).collect();
                out.push('…');
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim_end_matches('\n').to_string()
}

type Record<'a> = Vec<(&'a str, &'a str)>;

/// The records of a minified JSON array whose items are all objects.
fn objects(value: &str) -> Option<Vec<Record<'_>>> {
    split_array(value)?
        .into_iter()
        .map(split_object)
        .collect::<Option<Vec<_>>>()
        .filter(|records| !records.is_empty())
}

/// The records of an object keyed by name: each has `key`, then its value's
/// fields, or `value` when the values are not objects.
fn keyed(value: &str) -> Option<Vec<Record<'_>>> {
    let members = split_object(value)?;
    if members.len() < MIN_KEYED {
        return None;
    }
    let objects = members.iter().all(|(_, value)| value.starts_with('{'));
    let scalars = members
        .iter()
        .all(|(_, value)| !value.starts_with('{') && !value.starts_with('['));
    if !objects && !scalars {
        return None;
    }
    let records = members
        .into_iter()
        .map(|(key, value)| {
            let mut record = vec![("\"key\"", key)];
            match objects {
                true => record.extend(split_object(value)?),
                false => record.push(("\"value\"", value)),
            }
            Some(record)
        })
        .collect::<Option<_>>()?;
    Some(records)
}

/// The records that a card describes, and where they are.
struct Found<'a> {
    path: String,
    noun: &'static str,
    records: Vec<Record<'a>>,
    outside: Members<'a>,
}

/// The members of an object, as `(key, value)` JSON texts. A value is owned
/// when it holds the members of a nested object that a card names.
type Members<'a> = Vec<(&'a str, Cow<'a, str>)>;

/// `members` as the text of one JSON object.
fn object_of(members: &Members<'_>) -> String {
    let members: Vec<String> = members
        .iter()
        .map(|(key, value)| format!("{key}:{value}"))
        .collect();
    format!("{{{}}}", members.join(","))
}

/// The `Found` of a list of records at `path`.
fn list<'a>(path: String, records: Vec<Record<'a>>, outside: Members<'a>) -> Found<'a> {
    Found {
        path,
        noun: "records",
        records,
        outside,
    }
}

/// The `Found` of an object keyed by name at `path`, from `keyed`.
fn map<'a>(path: String, records: Vec<Record<'a>>, outside: Members<'a>) -> Found<'a> {
    Found {
        path,
        noun: "keys",
        records,
        outside,
    }
}

/// How many objects deep [`records_in`] looks for records past the wrappers,
/// such as `.data` in `{"status":…,"data":{"groups":[…]}}`.
const MAX_DEPTH: usize = 4;

/// The records in minified JSON, inside any one-member wrapper objects: a
/// top-level list of objects; else the largest member that is one; else the
/// object itself, or its largest member, keyed by name; else the records in
/// its largest member that is an object, down to [`MAX_DEPTH`], when they are
/// at least half of the object. `at` is the jq path of the string that holds
/// `json`, or empty, and the path of the records starts with it ([`in_string`]).
fn records_in<'a>(json: &'a str, at: &str) -> Option<Found<'a>> {
    let mut found = records_at(json, MAX_DEPTH)?;
    found.path = in_string(at, &found.path);
    Some(found)
}

/// The records in `json`, with the members outside them under the keys of
/// its one-member wrappers, so each member keeps its own jq path.
fn records_at(json: &str, depth: usize) -> Option<Found<'_>> {
    let mut found = records_inside_wrappers(json, depth)?;
    let (wrappers, _) = unwrap(json);
    if let Some((first, rest)) = wrappers.split_first()
        && !found.outside.is_empty()
    {
        let nested = rest
            .iter()
            .rev()
            .fold(object_of(&found.outside), |nested, wrapper| {
                format!("{{{wrapper}:{nested}}}")
            });
        found.outside = vec![(*first, Cow::Owned(nested))];
    }
    Some(found)
}

fn records_inside_wrappers(json: &str, depth: usize) -> Option<Found<'_>> {
    let (wrappers, json) = unwrap(json);
    let prefix: String = wrappers.iter().map(|key| jq_path(key)).collect();
    let at = |path: String| {
        if path.is_empty() {
            ".".to_string()
        } else {
            path
        }
    };
    if json.starts_with('[') {
        return Some(list(at(prefix), objects(json)?, Vec::new()));
    }
    let members = split_object(json)?;
    let largest = |test: &dyn Fn(&str) -> bool| {
        members
            .iter()
            .enumerate()
            .filter(|(_, (_, value))| test(value))
            .max_by_key(|(_, (_, value))| value.len())
            .map(|(i, _)| i)
    };
    let outside = |skip: usize| {
        members
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != skip)
            .map(|(_, (key, value))| (*key, Cow::Borrowed(*value)))
            .collect()
    };
    if let Some(i) = largest(&|value| objects(value).is_some()) {
        let (key, value) = members.get(i)?;
        return Some(list(
            format!("{prefix}{}", jq_path(key)),
            objects(value)?,
            outside(i),
        ));
    }
    if let Some(found) = keyed(json) {
        return Some(map(at(prefix), found, Vec::new()));
    }
    if let Some(i) = largest(&|value| keyed(value).is_some()) {
        let (key, value) = members.get(i)?;
        return Some(map(
            format!("{prefix}{}", jq_path(key)),
            keyed(value)?,
            outside(i),
        ));
    }
    let depth = depth.checked_sub(1)?;
    let i = largest(&|value| value.starts_with('{'))?;
    let (key, value) = members.get(i)?;
    let mut found = records_at(value, depth)?;
    found.path = format!("{prefix}{}{}", jq_path(key), found.path);
    let mut outer = outside(i);
    if !found.outside.is_empty() {
        outer.insert(i, (*key, Cow::Owned(object_of(&found.outside))));
    }
    // Records deep inside are the answer only when they are most of it; a
    // short list inside one ticket or one review is a detail of that record.
    if object_of(&outer).len() * 2 > json.len() {
        return None;
    }
    found.outside = outer;
    Some(found)
}

/// The `jq` path of a member of the top-level object, from its key's text.
pub(super) fn jq_path(key: &str) -> String {
    let name = key.trim_matches('"');
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        format!(".{name}")
    } else {
        format!(".{key}")
    }
}

/// The most distinct fields of records that a card describes; records with
/// more, such as one key each, read better as text.
const MAX_FIELDS: usize = 100;

/// The card of the records that `found` holds.
fn card(found: &Found<'_>) -> Option<String> {
    let (path, records, outside) = (&found.path, &found.records, &found.outside);
    let first = records.first()?;
    let mut fields: Vec<&str> = Vec::new();
    for record in records {
        for (key, _) in record {
            if !fields.contains(key) {
                fields.push(key);
                if fields.len() > MAX_FIELDS {
                    return None;
                }
            }
        }
    }
    let name = |key: &str| key.trim_matches('"').to_string();
    let mut out = format!(
        "[preview: {} {}{}]\nfields: {}",
        records.len(),
        found.noun,
        if path == "." {
            String::new()
        } else {
            format!(" in {path}")
        },
        fields
            .iter()
            .map(|key| name(key))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !outside.is_empty() {
        out.push_str(&format!(
            "\noutside the records: {}",
            cut(&object_of(outside), 1_500)
        ));
    }
    let few = records.len() <= MAX_LISTED;
    let (same, mut lines) = field_lines(records, &fields, few);
    if !same.is_empty() {
        let same_lines: Vec<&str> = same.iter().map(|(_, line)| line.as_str()).collect();
        lines.insert(
            0,
            format!("same in every record: {}", same_lines.join(", ")),
        );
    }
    let mut used = 0;
    let mut left = Vec::new();
    for line in lines {
        if used + line.len() > BUDGET / 2 {
            left.push(line.split(':').next().unwrap_or_default().to_string());
            continue;
        }
        used += line.len();
        out.push_str(&format!("\n  {line}"));
    }
    if !left.is_empty() {
        out.push_str(&format!(
            "\n  not shown, for room: {}",
            cut(&left.join(", "), 500)
        ));
    }
    if few {
        let skip: Vec<&str> = same.iter().map(|(key, _)| *key).collect();
        out.push_str("\neach record (a long value as its size):");
        for (i, record) in records.iter().enumerate() {
            let line = record_line(i + 1, record, &skip);
            if used + line.len() > BUDGET {
                out.push_str(&format!("\n  … and {} more records", records.len() - i));
                break;
            }
            used += line.len();
            out.push_str(&format!("\n  {line}"));
        }
        return Some(out);
    }
    let members: Vec<String> = first
        .iter()
        .map(|(key, value)| format!("{key}:{value}"))
        .collect();
    out.push_str(&format!(
        "\nfirst record: {}",
        cut(&format!("{{{}}}", members.join(",")), 500)
    ));
    Some(out)
}

/// The summary of each field of `records`, in `fields` order: the fields with
/// one value in every record, as `(key, "name=value")`, and a line for each
/// other field. In a short list (`few`), a field whose values never repeat has
/// no line, because each record shows it.
fn field_lines<'a>(
    records: &[Record<'a>],
    fields: &[&'a str],
    few: bool,
) -> (Vec<(&'a str, String)>, Vec<String>) {
    let name = |key: &str| key.trim_matches('"').to_string();
    let mut same = Vec::new();
    let mut lines = Vec::new();
    for key in fields {
        let (values, labels): (Vec<&str>, Vec<&str>) = records
            .iter()
            .filter_map(|record| {
                let value = record.iter().find(|(k, _)| k == key)?.1;
                let label = match record.first() {
                    Some((first, label)) if first != key => *label,
                    _ => "",
                };
                Some((value, label))
            })
            .unzip();
        let line = field_line(&values, &labels);
        match line {
            FieldLine::Same(value) if values.len() == records.len() => {
                same.push((*key, format!("{}={}", name(key), cut(value, 60))));
                continue;
            }
            FieldLine::Line(_) if few && distinct(&values) == values.len() => continue,
            FieldLine::Same(value) => lines.push(format!("{}: {}", name(key), cut(value, 60))),
            FieldLine::Line(line) => lines.push(format!("{}: {line}", name(key))),
        }
        if values.len() < records.len()
            && let Some(line) = lines.last_mut()
        {
            line.push_str(&format!(
                " (in {} of {} records)",
                values.len(),
                records.len()
            ));
        }
    }
    (same, lines)
}

/// The most records that a card lists one by one.
const MAX_LISTED: usize = 30;

/// The most characters of a value that a record line shows whole.
const SHORT_VALUE: usize = 100;

/// One record of a short list: each field not in `skip`, with a value of more
/// than `SHORT_VALUE` characters, or an object or a list, given by its size.
fn record_line(n: usize, record: &Record<'_>, skip: &[&str]) -> String {
    let fields: Vec<String> = record
        .iter()
        .filter(|(key, _)| !skip.contains(key))
        .map(|(key, value)| {
            let name = key.trim_matches('"');
            let size = value.chars().count();
            if size <= SHORT_VALUE && !value.starts_with('{') && !value.starts_with('[') {
                return format!("{name}={value}");
            }
            match value.chars().next() {
                Some('[') => format!("{name}=‹list, {size} chars›"),
                Some('{') => format!("{name}=‹object, {size} chars›"),
                _ => format!("{name}=‹{size} chars›"),
            }
        })
        .collect();
    format!("{n}. {}", fields.join(" "))
}

/// How many distinct values `values` holds.
fn distinct(values: &[&str]) -> usize {
    values
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
}

enum FieldLine<'a> {
    Same(&'a str),
    Line(String),
}

/// The most records that a rare value names by their first field.
const MAX_NAMED: usize = 5;

/// What a card says of one field's values: one value; up to `MAX_COUNTED`
/// values with their counts, and a rare value with the first field of each of
/// its records (`labels`); the range of numbers or dates; or how many
/// distinct values, with examples.
fn field_line<'a>(values: &[&'a str], labels: &[&str]) -> FieldLine<'a> {
    let mut counts: Vec<(&str, usize, Vec<&str>)> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for (value, label) in values.iter().zip(labels) {
        match index.get(value).and_then(|i| counts.get_mut(*i)) {
            Some((_, count, named)) => {
                *count += 1;
                named.push(label);
            }
            None => {
                index.insert(value, counts.len());
                counts.push((value, 1, vec![*label]));
            }
        }
    }
    if let [(value, _, _)] = counts.as_slice() {
        return FieldLine::Same(value);
    }
    let distinct = counts.len();
    if distinct <= MAX_COUNTED {
        counts.sort_by_key(|(_, count, _)| std::cmp::Reverse(*count));
        let listed: Vec<String> = counts
            .iter()
            .map(|(value, count, named)| {
                let rare = *count <= MAX_NAMED
                    && count * 4 <= values.len()
                    && *count < counts.first().map_or(0, |(_, top, _)| *top);
                match rare && named.iter().all(|label| !label.is_empty()) {
                    true => format!(
                        "{} ×{count} ({})",
                        cut(value, 40),
                        cut(&named.join(", "), 200)
                    ),
                    false => format!("{} ×{count}", cut(value, 40)),
                }
            })
            .collect();
        return FieldLine::Line(listed.join(", "));
    }
    let numbers: Option<Vec<(f64, &str)>> = values
        .iter()
        .map(|value| {
            value
                .trim_matches('"')
                .parse::<f64>()
                .ok()
                .map(|n| (n, *value))
        })
        .collect();
    if let Some(mut numbers) = numbers {
        numbers.sort_by(|a, b| a.0.total_cmp(&b.0));
        if let (Some((_, low)), Some((_, high))) = (numbers.first(), numbers.last()) {
            return FieldLine::Line(format!("{distinct} distinct, {low} … {high}"));
        }
    }
    if values.iter().all(|value| is_date(value)) {
        let low = values.iter().min().copied().unwrap_or_default();
        let high = values.iter().max().copied().unwrap_or_default();
        return FieldLine::Line(format!("{distinct} distinct, {low} … {high}"));
    }
    if let Some(keys) = values.first().and_then(|value| split_object(value)) {
        let keys: Vec<&str> = keys.iter().map(|(key, _)| key.trim_matches('"')).collect();
        return FieldLine::Line(format!(
            "{distinct} distinct objects {{{}}}",
            keys.join(", ")
        ));
    }
    let examples: Vec<String> = counts
        .iter()
        .take(2)
        .map(|(value, _, _)| cut(value, 40))
        .collect();
    FieldLine::Line(format!("{distinct} distinct, e.g. {}", examples.join(", ")))
}

/// Whether a JSON value is a string that starts with an ISO date (`2026-01-10`),
/// so that its text order is its time order.
fn is_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 11
        && bytes.first() == Some(&b'"')
        && bytes
            .get(1..5)
            .is_some_and(|year| year.iter().all(u8::is_ascii_digit))
        && bytes.get(5) == Some(&b'-')
        && bytes.get(8) == Some(&b'-')
}

/// `text` cut to `max` characters, with `…` when it was cut.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The preview of `text`, which the file holds as it is, with its note.
    fn shown_of(text: &str, _file: &str) -> String {
        let (preview, note) = of(text, text, SMALL_ROOM);
        format!("{preview}\n{note}")
    }

    const FILE: &str = "/mnt/mcp/shop/_tools_results/list_orders/1/content/1.json";

    fn orders(n: usize) -> String {
        let records: Vec<String> = (0..n)
            .map(|i| {
                let status = ["completed", "completed", "processing", "refunded", "completed"][i % 5];
                format!(
                    "{{\"id\": {}, \"status\": \"{status}\", \"total\": \"{}.50\", \"currency\": \"USD\", \
                     \"created_at\": \"2026-01-{:02}T10:00:00Z\", \"customer\": {{\"id\": {}, \"email\": \"u{}@example.com\"}}}}",
                    5000 + i,
                    10 + i,
                    1 + i % 28,
                    300 + i % 40,
                    i % 40
                )
            })
            .collect();
        format!(
            "{{\"orders\": [{}], \"page\": 1, \"total_count\": 1170}}",
            records.join(", ")
        )
    }

    #[test]
    fn a_list_of_records_gets_a_card_that_describes_all_of_them_and_names_its_file() {
        let json = orders(300);
        let preview = shown_of(&json, FILE);

        assert!(
            preview.starts_with("[preview: 300 records in .orders]"),
            "{preview}"
        );
        assert!(
            preview.contains("fields: id, status, total, currency, created_at, customer"),
            "{preview}"
        );
        assert!(
            preview.contains(r#"outside the records: {"page":1,"total_count":1170}"#),
            "{preview}"
        );
        assert!(
            preview.contains(r#"same in every record: currency="USD""#),
            "{preview}"
        );
        assert!(
            preview.contains(r#"status: "completed" ×180, "processing" ×60, "refunded" ×60"#),
            "{preview}"
        );
        assert!(
            preview.contains("id: 300 distinct, 5000 … 5299"),
            "{preview}"
        );
        assert!(
            preview.contains(r#"total: 300 distinct, "10.50" … "309.50""#),
            "{preview}"
        );
        assert!(
            preview.contains("customer: 40 distinct objects {id, email}"),
            "{preview}"
        );
        assert!(preview.contains("first record: {\"id\":5000"), "{preview}");
        assert!(preview.ends_with("; search .orders with jq"), "{preview}");
        assert!(
            preview.chars().count() < 2_500,
            "{} characters",
            preview.chars().count()
        );
    }

    #[test]
    fn a_list_inside_wrapper_objects_gets_a_card_with_its_full_jq_path() {
        let json = format!("{{\"content\": {}}}", orders(300));
        let preview = shown_of(&json, FILE);

        assert!(
            preview.starts_with("[preview: 300 records in .content.orders]"),
            "{preview}"
        );
        assert!(
            preview.contains("search .content.orders with jq"),
            "{preview}"
        );
    }

    #[test]
    fn a_list_inside_an_object_next_to_other_members_gets_a_card_with_its_full_jq_path() {
        let json = format!("{{\"status\": \"success\", \"data\": {}}}", orders(300));
        let preview = shown_of(&json, FILE);

        assert!(
            preview.starts_with("[preview: 300 records in .data.orders]"),
            "{preview}"
        );
        assert!(
            preview.contains(
                r#"outside the records: {"status":"success","data":{"page":1,"total_count":1170}}"#
            ),
            "each member outside the records keeps its own path: {preview}"
        );
        assert!(preview.contains("search .data.orders with jq"), "{preview}");

        let wrapped = format!(
            "{{\"result\": {{\"status\": \"ok\", \"data\": {{\"wrap\": {}}}}}}}",
            orders(300)
        );
        let preview = shown_of(&wrapped, FILE);
        assert!(
            preview.starts_with("[preview: 300 records in .result.data.wrap.orders]"),
            "{preview}"
        );
        assert!(
            preview.contains(r#"outside the records: {"result":{"status":"ok","data":{"wrap":{"page":1,"total_count":1170}}}}"#),
            "a member under one-member wrappers keeps their keys: {preview}"
        );
    }

    /// `orders(300)` inside `levels` objects that each have a second member, so
    /// no level is a one-member wrapper.
    fn nested_orders(levels: usize) -> String {
        (0..levels).fold(orders(300), |inner, level| {
            format!("{{\"level\": {level}, \"next\": {inner}}}")
        })
    }

    #[test]
    fn a_short_list_deep_inside_one_large_record_gets_no_card() {
        let fields: Vec<String> = (0..60)
            .map(|i| format!("\"field{i}\": \"the value of field {i} of the ticket\""))
            .collect();
        let json = format!(
            "{{\"status\": \"success\", \"data\": {{\"ticket\": {{{}, \"labels\": [{{\"id\": 1}}, {{\"id\": 2}}]}}}}}}",
            fields.join(", ")
        );
        let preview = shown_of(&json, FILE);

        assert!(!preview.contains("records in"), "{preview}");
    }

    #[test]
    fn records_four_objects_down_get_a_card_and_records_five_objects_down_do_not() {
        let four = shown_of(&nested_orders(4), FILE);
        let five = shown_of(&nested_orders(5), FILE);

        assert!(
            four.starts_with("[preview: 300 records in .next.next.next.next.orders]"),
            "{four}"
        );
        assert!(!five.contains("300 records"), "{five}");
    }

    #[test]
    fn a_string_that_holds_most_of_the_answer_is_previewed_over_a_card_of_the_keys_next_to_it() {
        let metadata: Vec<String> = (0..12)
            .map(|i| format!("\"key{i}\": \"value {i}\""))
            .collect();
        let json = format!(
            "{{\"status\": \"success\", \"data\": {{\"metadata\": {{{}}}, \"content\": \"{}\"}}}}",
            metadata.join(", "),
            "a line of the document. ".repeat(800)
        );
        let preview = shown_of(&json, FILE);

        assert!(
            preview.starts_with("[preview: 1 lines of text in .data.content]"),
            "{preview}"
        );
    }

    #[test]
    fn an_object_keyed_by_name_gets_a_card_that_names_the_keys_of_a_rare_value() {
        let apis: Vec<String> = (0..600)
            .map(|i| {
                let status = if i % 200 == 7 {
                    "isNotAvailableIn"
                } else {
                    "isAvailableIn"
                };
                format!("\"EC2+Op{i}\": \"{status}\"")
            })
            .collect();
        let json = format!(
            "{{\"content\": {{\"result\": {{\"service_apis\": {{{}}}}}}}}}",
            apis.join(", ")
        );
        let preview = shown_of(&json, FILE);

        assert!(
            preview.starts_with("[preview: 600 keys in .content.result.service_apis]"),
            "{preview}"
        );
        assert!(preview.contains(
            r#"value: "isAvailableIn" ×597, "isNotAvailableIn" ×3 ("EC2+Op7", "EC2+Op207", "EC2+Op407")"#
        ), "{preview}");
        assert!(
            preview.contains("search .content.result.service_apis with jq"),
            "{preview}"
        );
    }

    #[test]
    fn an_answer_with_a_paging_token_says_there_are_more_pages_and_gives_the_token() {
        let more = more_pages(r#"{"content":{"result":{"items":{"a":1},"next_token":"abc123"}}}"#);
        assert_eq!(
            more.as_deref(),
            Some(
                "[this answer has more pages: \"next_token\" is \"abc123\". To get the next page, call the tool again with that value.]"
            )
        );
        let nested = more_pages(r#"{"items":[1],"pagination":{"page":1,"hasMore":true}}"#);
        assert!(nested.unwrap().contains("\"hasMore\" is true"));
        assert_eq!(
            more_pages(r#"{"items":[1],"next_token":null,"has_more":false}"#),
            None
        );
        assert_eq!(more_pages("not json"), None);
    }

    #[test]
    fn text_that_is_not_a_list_of_records_gets_its_start_and_its_line_count() {
        let text: String = (0..200)
            .map(|i| format!("line {i}: the job wrote batch {i}\n"))
            .collect();
        let preview = shown_of(&text, "/mnt/x/content/1.txt");

        assert!(
            preview.starts_with("[preview: 200 lines of text]\nline 0: the job"),
            "{preview}"
        );
        assert!(preview.ends_with("or search it with grep -n"), "{preview}");
        assert!(preview.chars().count() <= SMALL_ROOM);
    }

    fn guide(sections: usize) -> String {
        (1..=sections)
            .map(|i| format!("## Section {i}\n{}\n", "Text of the section. ".repeat(60)))
            .collect()
    }

    #[test]
    fn a_document_in_one_json_string_gets_its_outline_with_line_numbers_and_a_jq_path() {
        let json = serde_json::json!({ "markdown": format!("# Guide\n{}", guide(80)) }).to_string();
        let preview = shown_of(&json, FILE);

        assert!(
            preview.starts_with("[preview: 161 lines of text in .markdown]"),
            "{preview}"
        );
        assert!(
            preview.contains(
                "outline (line: heading):\n  1: # Guide\n  2: ## Section 1\n  4: ## Section 2"
            ),
            "{preview}"
        );
        assert!(
            preview.contains("more headings"),
            "a long outline is cut: {preview}"
        );
        assert!(preview.contains("start:\n# Guide"), "{preview}");
        assert!(
            preview.contains("read .markdown with jq -r, then a part with sed -n 'FROM,TOp'"),
            "{preview}"
        );
        assert!(
            preview.chars().count() < 2_600,
            "{} characters",
            preview.chars().count()
        );
    }

    #[test]
    fn a_plain_text_document_gets_its_outline_and_a_short_string_does_not_count_as_the_text() {
        let preview = shown_of(&guide(10), "/mnt/x/content/1.md");
        assert!(
            preview.contains("outline (line: heading):\n  1: ## Section 1\n  3: ## Section 2"),
            "{preview}"
        );
        assert!(
            preview.contains("read a part with sed -n 'FROM,TOp'"),
            "{preview}"
        );

        let mostly_numbers =
            serde_json::json!({ "title": "x", "values": (0..5000).collect::<Vec<_>>() })
                .to_string();
        assert!(!shown_of(&mostly_numbers, FILE).contains(" in .title"));
    }

    #[test]
    fn a_first_line_longer_than_the_room_is_cut() {
        let preview = shown_of(&"x".repeat(50_000), "/mnt/x/content/1.txt");
        assert!(preview.contains(&format!("{}…", "x".repeat(BUDGET))));
        assert!(preview.chars().count() <= SMALL_ROOM);
    }

    #[test]
    fn a_short_list_such_as_search_hits_shows_each_record_with_its_long_values_as_sizes() {
        let hits: Vec<String> = (0..20)
            .map(|i| {
                let snippet = "code ".repeat(400);
                format!(
                    "{{\"filePath\":\"src/f{i}.rs\",\"matches\":{},\"repo\":\"Pkg\",\"snippet\":\"{i} {snippet}\"}}",
                    i % 3
                )
            })
            .collect();
        let preview = shown_of(
            &format!(
                "{{\"results\":[{}],\"hasMoreResults\":true}}",
                hits.join(",")
            ),
            FILE,
        );

        assert!(
            preview.contains(r#"same in every record: repo="Pkg""#),
            "{preview}"
        );
        assert!(preview.contains("each record (a long value as its size):\n  1. filePath=\"src/f0.rs\" matches=0 snippet=‹2004 chars›"), "{preview}");
        assert!(
            preview.contains("20. filePath=\"src/f19.rs\""),
            "every hit is listed: {preview}"
        );
        assert!(!preview.contains("filePath: 20 distinct"), "{preview}");
        assert!(
            preview.chars().count() < 3_000,
            "{} characters",
            preview.chars().count()
        );
    }

    #[test]
    fn a_field_missing_from_some_records_says_how_many_have_it() {
        let records: Vec<String> = (0..40)
            .map(|i| {
                if i % 4 == 0 {
                    format!("{{\"id\":{i},\"code\":\"C-{i}\"}}")
                } else {
                    format!("{{\"id\":{i}}}")
                }
            })
            .collect();
        let preview = shown_of(&format!("[{}]", records.join(",")), FILE);

        assert!(preview.contains("fields: id, code"), "{preview}");
        assert!(preview.contains("(in 10 of 40 records)"), "{preview}");
    }

    #[test]
    fn records_with_many_distinct_fields_get_the_text_preview_and_stay_short() {
        let records: Vec<String> = (0..20_000)
            .map(|i| format!("{{\"2026-01-{i:05}\":1}}"))
            .collect();
        let preview = shown_of(&format!("[{}]", records.join(",")), FILE);

        assert!(preview.contains("lines of text"), "{preview}");
        assert!(
            preview.chars().count() < 3_000,
            "{} characters",
            preview.chars().count()
        );
    }

    #[test]
    fn a_rare_value_of_the_first_field_does_not_name_itself() {
        let records: Vec<String> = (0..40)
            .map(|i| {
                let kind = if i == 3 { "rare" } else { "common" };
                format!("{{\"kind\":\"{kind}\",\"id\":{i}}}")
            })
            .collect();
        let preview = shown_of(&format!("[{}]", records.join(",")), FILE);

        assert!(preview.contains(r#""rare" ×1"#), "{preview}");
        assert!(!preview.contains(r#""rare" ×1 ("#), "{preview}");
    }
}
