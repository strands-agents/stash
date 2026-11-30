//! A shorter view of a JSON tool result that keeps every value. A list of
//! records, or an object of at least [`MIN_KEYED`] members keyed by name, at any
//! depth, becomes a table that writes its field names once, and each field that
//! has one value in every record once. A member inside an object is named by
//! its path, `a.b`. Each value keeps the exact text that the server sent, so a
//! number past 2^53 keeps its digits. A view is used only when it decodes back
//! to the result, byte for byte, with the whitespace between tokens removed.
//!
//! ```text
//! [table of the JSON, every value kept: ...legend...]
//! total_count: 2
//! items[2]{number,title,state} same {"state":"open"}
//! [7,"bug"]
//! [9,"crash"]
//! ```

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

/// The fewest characters that a view must save, legend included, so that the
/// agent does not read a new layout for a small gain.
const MIN_SAVING: usize = 300;

/// The fewest members of an object that are read as records keyed by name,
/// such as `{"EC2+RunInstances": "isAvailableIn", ...}`: an object with fewer
/// is more often one record with fields than a list of entries.
pub(crate) const MIN_KEYED: usize = 10;

const LEGEND: &str = "[table of the JSON, every value kept: NAME[N]{a,b} is N records \
with fields a, b, one line each; NAME{N}{a,b} keys them by name; same {} holds fields equal in all; \
~ is a missing field; a.b is b inside a; a view, not the JSON text]";

/// The cell of a field that a record does not have. No JSON value is `~`, so
/// the decoder cannot read it as a value.
const ABSENT: &str = "~";

/// One part of a view: a member as `path: value`, or a table and its rows.
#[derive(Clone)]
enum Block {
    Line(String),
    Table(Table),
}

#[derive(Clone)]
struct Table {
    path: String,
    header: String,
    rows: Vec<String>,
    /// The characters of `rows`, each with its line break.
    chars: usize,
    keyed: bool,
    /// The rows that [`within`] cut off the end.
    left_out: usize,
}

impl Table {
    /// The line that names the rows that were cut off, when there are any.
    fn note(&self) -> Option<String> {
        (self.left_out > 0).then(|| {
            let what = if self.keyed { "members" } else { "records" };
            let of = if self.path.is_empty() {
                "the answer"
            } else {
                &self.path
            };
            format!("… and {} more {what} of {of}", self.left_out)
        })
    }

    /// The characters of [`Table::note`], with its line break.
    fn note_chars(&self) -> usize {
        self.note().map_or(0, |note| note.chars().count() + 1)
    }
}

/// A view of a JSON answer within a budget, from [`within`].
pub struct Within {
    pub view: String,
    /// The characters of the view before any row was cut.
    pub whole: usize,
    /// Whether a table lost rows.
    pub cut: bool,
}

/// The view of `json`, when it is valid JSON and the view saves at least
/// `MIN_SAVING` characters; else `None`.
pub fn shorter(json: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(json).ok()?;
    let compact = minify(json);
    let view = whole_blocks(&compact)
        .map(|blocks| render(&blocks))
        .unwrap_or(compact);
    (view.chars().count() + MIN_SAVING <= json.chars().count()).then_some(view)
}

/// The view of `json` in at most `budget` characters: while it is too long,
/// the table with the most characters loses rows from its end, and a line
/// names how many it left out. `None` when `json` has no view that decodes
/// back, or when it does not fit even with each table cut to its header.
/// The blocks of a JSON answer that has a view, built once so that each try at
/// a budget cuts rows from a copy and does not build the view again.
pub struct Built {
    blocks: Vec<Block>,
    whole: usize,
}

impl Built {
    /// The blocks of `json`; `None` when it is not valid JSON or has no view
    /// that decodes back.
    /// The blocks of JSON that [`minify`] made from valid JSON.
    pub fn of_minified(compact: &str) -> Option<Built> {
        let blocks = whole_blocks(compact)?;
        let whole = render(&blocks).chars().count();
        Some(Built { blocks, whole })
    }

    /// The view in at most `budget` characters, as [`within`] says.
    pub fn within(&self, budget: usize) -> Option<Within> {
        let mut blocks = self.blocks.clone();
        let (mut length, mut cut) = (self.whole, false);
        // The tables that have rows, the largest first, the first of equals.
        let mut tables: BinaryHeap<(usize, Reverse<usize>)> = blocks
            .iter()
            .enumerate()
            .filter_map(|(at, block)| match block {
                Block::Table(table) if !table.rows.is_empty() => Some((table.chars, Reverse(at))),
                _ => None,
            })
            .collect();
        while length > budget {
            let (_, Reverse(at)) = tables.pop()?;
            let Some(Block::Table(table)) = blocks.get_mut(at) else {
                continue;
            };
            cut = true;
            length = drop_rows(table, length, budget);
            if !table.rows.is_empty() {
                tables.push((table.chars, Reverse(at)));
            }
        }
        Some(Within {
            view: render(&blocks),
            whole: self.whole,
            cut,
        })
    }
}

/// The blocks of minified JSON, when they hold a table and decode back to it.
fn whole_blocks(compact: &str) -> Option<Vec<Block>> {
    let blocks = blocks(compact)?;
    (decode(&render(&blocks)).as_deref() == Some(compact)).then_some(blocks)
}

/// Remove rows from the end of `table` until a view of `length` characters
/// fits `budget`, counting the line that names the rows left out. The length
/// of the view after.
fn drop_rows(table: &mut Table, length: usize, budget: usize) -> usize {
    let mut length = length - table.note_chars();
    while length + table.note_chars() > budget
        && let Some(row) = table.rows.pop()
    {
        let chars = row.chars().count() + 1;
        length -= chars;
        table.chars -= chars;
        table.left_out += 1;
    }
    length + table.note_chars()
}

/// The characters of `rows`, each with its line break.
fn rows_chars(rows: &[String]) -> usize {
    rows.iter().map(|row| row.chars().count() + 1).sum()
}

/// The text of a view: the legend, then each block on its lines.
fn render(blocks: &[Block]) -> String {
    let mut out = String::from(LEGEND);
    for block in blocks {
        match block {
            Block::Line(line) => {
                out.push('\n');
                out.push_str(line);
            }
            Block::Table(table) => {
                out.push('\n');
                out.push_str(&table.header);
                for row in &table.rows {
                    out.push('\n');
                    out.push_str(row);
                }
                if let Some(note) = table.note() {
                    out.push('\n');
                    out.push_str(&note);
                }
            }
        }
    }
    out
}

/// The blocks of minified JSON, when it has at least one table: the answer as
/// one table, or each member of the object at its path.
fn blocks(json: &str) -> Option<Vec<Block>> {
    if let Some(table) = table_of("", json) {
        return Some(vec![Block::Table(table)]);
    }
    let mut blocks = Vec::new();
    members_of("", json, &mut blocks)?.then_some(blocks)
}

/// The blocks of each member of the object `json`, at `prefix`: a table, the
/// members of an object that holds a table, or one line. Whether any member
/// holds a table; `None` for a key that a path cannot name.
fn members_of(prefix: &str, json: &str, out: &mut Vec<Block>) -> Option<bool> {
    let mut any = false;
    for (key, value) in split_object(json)? {
        let path = match prefix.is_empty() {
            true => bare(key)?.to_string(),
            false => format!("{prefix}.{}", bare(key)?),
        };
        if let Some(table) = table_of(&path, value) {
            out.push(Block::Table(table));
            any = true;
            continue;
        }
        let mut inner = Vec::new();
        if value.starts_with('{') && members_of(&path, value, &mut inner) == Some(true) {
            out.append(&mut inner);
            any = true;
            continue;
        }
        out.push(Block::Line(format!("{path}: {value}")));
    }
    Some(any)
}

/// The table of `value` at `path`: a list of at least two records, or an
/// object of at least [`MIN_KEYED`] members whose values are records.
fn table_of(path: &str, value: &str) -> Option<Table> {
    if value.starts_with('[') {
        let items = split_array(value)?;
        let (fields, same, rows) = grid(&items)?;
        return Some(Table {
            path: path.to_string(),
            header: format!("{path}[{}]{{{fields}}}{same}", items.len()),
            chars: rows_chars(&rows),
            rows,
            keyed: false,
            left_out: 0,
        });
    }
    let members = split_object(value)?;
    if members.len() < MIN_KEYED {
        return None;
    }
    let values: Vec<&str> = members.iter().map(|(_, value)| *value).collect();
    let (fields, same, cells) = grid(&values)?;
    let rows: Vec<String> = members
        .iter()
        .zip(cells)
        .map(|((key, _), cells)| format!("{key}:{cells}"))
        .collect();
    Some(Table {
        path: path.to_string(),
        header: format!("{path}{{{}}}{{{fields}}}{same}", members.len()),
        chars: rows_chars(&rows),
        rows,
        keyed: true,
        left_out: 0,
    })
}

/// The field names, the ` same {...}` part, and one `[values]` row for each of
/// at least two records.
fn grid(records: &[&str]) -> Option<(String, String, Vec<String>)> {
    if records.len() < 2 {
        return None;
    }
    let columns = columns(records)?;
    // A table of mostly absent cells is longer than the records, and harder
    // to read.
    let cells = columns.len() * records.len();
    let absent = columns
        .iter()
        .flat_map(|(_, cells)| cells)
        .filter(|cell| cell.is_none())
        .count();
    if absent * 2 > cells {
        return None;
    }
    // A field that a record does not have is not the same in all.
    let constant: Vec<bool> = columns
        .iter()
        .map(|(_, cells)| {
            let first = cells.first().copied().flatten();
            cells.iter().all(|cell| *cell == first)
        })
        .collect();
    let fields: Vec<&str> = columns.iter().map(|(name, _)| name.as_str()).collect();
    let mut same = Vec::new();
    for ((name, cells), constant) in columns.iter().zip(&constant) {
        if let Some(first) = cells.first().copied().flatten().filter(|_| *constant) {
            same.push(format!("\"{name}\":{first}"));
        }
    }
    let rows = (0..records.len())
        .map(|row| {
            let values: Vec<&str> = columns
                .iter()
                .zip(&constant)
                .filter(|(_, constant)| !**constant)
                .filter_map(|((_, cells), _)| cells.get(row).map(|cell| cell.unwrap_or(ABSENT)))
                .collect();
            format!("[{}]", values.join(","))
        })
        .collect();
    let same = match same.is_empty() {
        true => String::new(),
        false => format!(" same {{{}}}", same.join(",")),
    };
    Some((fields.join(","), same, rows))
}

/// A field's name, and its cell in each record: `None` where the record does
/// not have it.
type Column<'a> = (String, Vec<Option<&'a str>>);

/// The keys of a record's members, in order.
fn keys_of<'a>(record: &[(&'a str, &'a str)]) -> impl Iterator<Item = &'a str> {
    record.iter().map(|(key, _)| *key)
}

/// Each key of `records`, in one order that the keys of every record follow,
/// so that a row decodes to its record's own key order. `None` when two
/// records give the same keys in different orders, or one record gives a key
/// twice, or there are more than twice as many keys as the largest record
/// has. Such a table would be mostly absent cells, which `grid` refuses, and
/// the cap keeps the work linear in the records of an untrusted answer.
fn union_of<'a>(records: &[Vec<(&'a str, &'a str)>]) -> Option<Vec<&'a str>> {
    let most = records.iter().map(Vec::len).max().unwrap_or(0);
    // Each key once, in the order it is first seen; the keys that must come
    // after it; and how many keys must come before it.
    let mut keys: Vec<&str> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut after: Vec<Vec<usize>> = Vec::new();
    let mut before: Vec<usize> = Vec::new();
    // The last record, counted from 1, that gave each key: a record that gives
    // it again gives it twice.
    let mut seen_in: Vec<usize> = Vec::new();
    for (n, record) in records.iter().enumerate() {
        let mut previous: Option<usize> = None;
        for key in keys_of(record) {
            let at = match index.get(key) {
                Some(&at) => at,
                None if keys.len() >= 2 * most => return None,
                None => {
                    index.insert(key, keys.len());
                    keys.push(key);
                    after.push(Vec::new());
                    before.push(0);
                    seen_in.push(0);
                    keys.len() - 1
                }
            };
            let seen = seen_in.get_mut(at)?;
            if *seen == n + 1 {
                return None;
            }
            *seen = n + 1;
            if let Some(previous) = previous {
                let next = after.get_mut(previous)?;
                if !next.contains(&at) {
                    next.push(at);
                    *before.get_mut(at)? += 1;
                }
            }
            previous = Some(at);
        }
    }
    // A topological order of the keys. Of the keys that can come next, the
    // one seen first comes first; a cycle leaves keys out, and gives `None`.
    let mut ready: Vec<usize> = (0..keys.len())
        .filter(|at| before.get(*at) == Some(&0))
        .collect();
    let mut order = Vec::with_capacity(keys.len());
    while let Some((slot, _)) = ready.iter().enumerate().min_by_key(|(_, at)| **at) {
        let at = ready.swap_remove(slot);
        order.push(*keys.get(at)?);
        for &next in after.get(at)? {
            let count = before.get_mut(next)?;
            *count -= 1;
            if *count == 0 {
                ready.push(next);
            }
        }
    }
    (order.len() == keys.len()).then_some(order)
}

/// The columns of records with bare keys, each with its cell in every record,
/// or `None` in a record that does not have the field. A field that every
/// record has, whose values are all records with the same keys, becomes their
/// columns, named `field.key`: an absent cell inside it could not tell `{}`
/// from no field.
fn columns<'a>(records: &[&'a str]) -> Option<Vec<Column<'a>>> {
    let split: Vec<Vec<(&str, &str)>> = records
        .iter()
        .map(|record| split_object(record))
        .collect::<Option<_>>()?;
    let keys = union_of(&split)?;
    if keys.is_empty() {
        return None;
    }
    // Each record's cells, filled in one pass over its members.
    let index: HashMap<&str, usize> = keys
        .iter()
        .enumerate()
        .map(|(at, key)| (*key, at))
        .collect();
    let mut grid: Vec<Vec<Option<&str>>> = vec![vec![None; split.len()]; keys.len()];
    for (row, record) in split.iter().enumerate() {
        for (key, value) in record {
            let column = grid.get_mut(*index.get(key)?)?;
            *column.get_mut(row)? = Some(*value);
        }
    }
    let mut out = Vec::new();
    for (key, cells) in keys.into_iter().zip(grid) {
        let name = bare(key)?;
        let nested = cells
            .iter()
            .map(|cell| cell.filter(|cell| cell.starts_with('{')))
            .collect::<Option<Vec<&str>>>()
            .and_then(|objects| columns(&objects))
            .filter(|inner| {
                inner
                    .iter()
                    .all(|(_, cells)| cells.iter().all(Option::is_some))
            });
        match nested {
            Some(inner) => out.extend(
                inner
                    .into_iter()
                    .map(|(sub, cells)| (format!("{name}.{sub}"), cells)),
            ),
            None => out.push((name.to_string(), cells)),
        }
    }
    Some(out)
}

/// `json` with the whitespace between its tokens removed.
pub(crate) fn minify(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for c in json.chars() {
        if in_string {
            out.push(c);
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
        } else if !c.is_ascii_whitespace() {
            in_string = c == '"';
            out.push(c);
        }
    }
    out
}

/// The byte where the value that starts at `start` of minified JSON ends.
fn value_end(json: &[u8], start: usize) -> Option<usize> {
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (i, &b) in json.iter().enumerate().skip(start) {
        if in_string {
            match (escaped, b) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => {
                    in_string = false;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' if depth == 0 => return Some(i),
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            b',' | b':' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    (depth == 0 && !in_string).then_some(json.len())
}

/// The items of a minified JSON array, each as its text.
pub(crate) fn split_array(json: &str) -> Option<Vec<&str>> {
    let inner = json.strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();
    let mut at = 0;
    while at < inner.len() {
        let end = value_end(inner.as_bytes(), at)?;
        items.push(inner.get(at..end)?);
        at = end + 1;
    }
    Some(items)
}

/// The members of a minified JSON object, each as its key's text (with its
/// quotes) and its value's text, in order.
pub(crate) fn split_object(json: &str) -> Option<Vec<(&str, &str)>> {
    let inner = json.strip_prefix('{')?.strip_suffix('}')?;
    let mut members = Vec::new();
    let mut at = 0;
    while at < inner.len() {
        let key_end = value_end(inner.as_bytes(), at)?;
        let value_start = key_end + 1;
        let value_end = value_end(inner.as_bytes(), value_start)?;
        members.push((inner.get(at..key_end)?, inner.get(value_start..value_end)?));
        at = value_end + 1;
    }
    Some(members)
}

/// The name inside a key's quotes, when it can stand in a header or a path as
/// it is ([`is_name`]).
fn bare(key: &str) -> Option<&str> {
    let name = key.strip_prefix('"')?.strip_suffix('"')?;
    is_name(name).then_some(name)
}

/// Whether `name` is not empty, has no space at either end, has no `: `, and
/// has none of the characters that a header, a path, or a list of fields uses:
/// `"`, `\`, `[`, `]`, `{`, `}`, `,`, `.`, or a control character. A view that
/// still reads a name wrongly is not used, because it does not decode back.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && !name.contains(": ")
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\' | '[' | ']' | '{' | '}' | ',' | '.'))
}

/// Whether `text` is a path of names, `a` or `a.b.c`.
fn is_path(text: &str) -> bool {
    text.split('.').all(is_name)
}

/// The keys of the objects with one member that wrap the rest of minified
/// JSON, as `{"content":{"result":[...]}}` wraps `{"result":[...]}`, and the
/// rest.
pub(crate) fn unwrap(json: &str) -> (Vec<&str>, &str) {
    let mut keys = Vec::new();
    let mut inner = json;
    while let Some([(key, value)]) = split_object(inner).as_deref()
        && value.starts_with('{')
    {
        keys.push(*key);
        inner = value;
    }
    (keys, inner)
}

/// The minified JSON that a view stands for.
fn decode(view: &str) -> Option<String> {
    let body = view.strip_prefix(LEGEND)?.strip_prefix('\n')?;
    let mut lines = body.lines().peekable();
    let first = *lines.peek()?;
    if first.starts_with('[') || first.starts_with('{') {
        let (path, json) = decode_table(&mut lines)?;
        return (path.is_empty() && lines.next().is_none()).then_some(json);
    }
    let mut members = Vec::new();
    while let Some(line) = lines.peek().copied() {
        match line.split_once(": ") {
            Some((path, value)) if is_path(path) => {
                lines.next();
                members.push((path, value.to_string()));
            }
            _ => members.push(decode_table(&mut lines)?),
        }
    }
    assemble(&members)
}

/// A table's path and its JSON, from its header and the line of each record;
/// it takes those lines from `lines`.
fn decode_table<'a>(lines: &mut impl Iterator<Item = &'a str>) -> Option<(&'a str, String)> {
    let header = lines.next()?;
    let (path, rest) = header.split_at(header.find(['[', '{'])?);
    if !path.is_empty() && !is_path(path) {
        return None;
    }
    let keyed = rest.starts_with('{');
    let (count, rest) = match keyed {
        true => rest.strip_prefix('{')?.split_once("}{")?,
        false => rest.strip_prefix('[')?.split_once("]{")?,
    };
    let (fields, rest) = rest.split_once('}')?;
    let count: usize = count.parse().ok()?;
    let same = match rest.strip_prefix(" same ") {
        Some(same) => split_object(same)?,
        None if rest.is_empty() => Vec::new(),
        None => return None,
    };
    let fields: Vec<&str> = fields.split(',').collect();
    let mut items = Vec::new();
    for _ in 0..count {
        let line = lines.next()?;
        let item = match keyed {
            true => {
                let (key, cells) = line.split_at(value_end(line.as_bytes(), 0)?);
                format!(
                    "{key}:{}",
                    record_of(&fields, &same, cells.strip_prefix(':')?)?
                )
            }
            false => record_of(&fields, &same, line)?,
        };
        items.push(item);
    }
    let json = match keyed {
        true => format!("{{{}}}", items.join(",")),
        false => format!("[{}]", items.join(",")),
    };
    Some((path, json))
}

/// The record that one row stands for: each field from the row, or from
/// `same`, in the order of `fields`, without the fields that are [`ABSENT`].
fn record_of(fields: &[&str], same: &[(&str, &str)], row: &str) -> Option<String> {
    let mut values = split_array(row)?.into_iter();
    let mut members: Vec<(&str, String)> = Vec::new();
    for field in fields {
        let key = format!("\"{field}\"");
        let value = match same.iter().find(|(same_key, _)| *same_key == key) {
            Some((_, value)) => *value,
            None => values.next()?,
        };
        if value != ABSENT {
            members.push((*field, value.to_string()));
        }
    }
    if values.next().is_some() {
        return None;
    }
    assemble(&members)
}

/// The minified JSON object of `members`, each at its path: the members that
/// share a first name, one after another, make that name's object.
fn assemble(members: &[(&str, String)]) -> Option<String> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some((path, value)) = members.get(at) {
        let Some((name, _)) = path.split_once('.') else {
            out.push(format!("\"{path}\":{value}"));
            at += 1;
            continue;
        };
        let inner: Vec<(&str, String)> = members
            .get(at..)?
            .iter()
            .map_while(|(path, value)| {
                let rest = path.strip_prefix(name)?.strip_prefix('.')?;
                Some((rest, value.clone()))
            })
            .collect();
        at += inner.len();
        out.push(format!("\"{name}\":{}", assemble(&inner)?));
    }
    Some(format!("{{{}}}", out.join(",")))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::Value;

    use super::*;
    use crate::shown::tests::{grows_linearly, json_value, records};

    fn within(json: &str, budget: usize) -> Option<Within> {
        serde_json::from_str::<serde::de::IgnoredAny>(json).ok()?;
        Built::of_minified(&minify(json))?.within(budget)
    }

    fn orders(n: usize) -> String {
        let records: Vec<String> = (0..n)
            .map(|i| {
                format!(
                    "    {{\n      \"id\": {},\n      \"status\": \"completed\",\n      \"total\": \"{i}.50\",\n      \
                     \"currency\": \"USD\",\n      \"customer\": \"user{i}@example.com\"\n    }}",
                    1000 + i
                )
            })
            .collect();
        format!(
            "{{\n  \"orders\": [\n{}\n  ],\n  \"has_more\": false\n}}",
            records.join(",\n")
        )
    }

    #[test]
    fn a_list_of_records_writes_its_fields_and_its_shared_values_once_and_decodes_back() {
        let json = orders(10);
        let view = shorter(&json).unwrap();

        assert!(view.contains(
            "orders[10]{id,status,total,currency,customer} same {\"status\":\"completed\",\"currency\":\"USD\"}\n\
             [1000,\"0.50\",\"user0@example.com\"]"
        ));
        assert!(view.ends_with("\nhas_more: false"));
        assert!(
            view.contains("a view, not the JSON text]"),
            "the legend says that the view is not the text: {view}"
        );
        assert_eq!(decode(&view), Some(minify(&json)));
        assert!(
            view.len() * 5 < json.len() * 3,
            "{} of {}",
            view.len(),
            json.len()
        );
    }

    #[test]
    fn a_value_keeps_the_exact_text_that_the_server_sent() {
        let json = format!(
            "[{}]",
            (0..20)
                .map(|i| format!("{{\"id\": 12345678901234567890{i}, \"price\": 1.{i}0, \"note\": \"a \\\"b\\\" c\"}}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let view = shorter(&json).unwrap();

        assert!(view.contains("[123456789012345678900,1.00]"), "{view}");
        assert!(view.contains(r#"same {"note":"a \"b\" c"}"#), "{view}");
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    #[test]
    fn records_whose_keys_come_in_different_orders_get_only_the_whitespace_removed() {
        let records: Vec<String> = (0..20)
            .map(|i| match i % 2 {
                0 => format!("{{ \"id\": {i}, \"code\": \"C-{i}\" }}"),
                _ => format!("{{ \"code\": \"C-{i}\", \"id\": {i} }}"),
            })
            .collect();
        let json = format!("[\n  {}\n]", records.join(",\n  "));
        let pretty = format!("{json}{}", " ".repeat(400));

        assert_eq!(shorter(&pretty), Some(minify(&json)));
    }

    #[test]
    fn a_field_that_some_records_lack_is_an_absent_cell_and_decodes_back() {
        let records: Vec<String> = (0..20)
            .map(|i| match i % 2 {
                0 => format!("{{ \"id\": {i} }}"),
                _ => format!("{{ \"id\": {i}, \"code\": \"C-{i}\", \"note\": null }}"),
            })
            .collect();
        let json = format!("[\n  {}\n]", records.join(",\n  "));
        let pretty = format!("{json}{}", " ".repeat(400));

        let view = shorter(&pretty).unwrap();

        assert!(
            view.contains("\n[20]{id,code,note}\n[0,~,~]\n[1,\"C-1\",null]\n"),
            "an absent field is `~`, and a null stays null: {view}"
        );
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    #[test]
    fn the_columns_of_wide_records_are_found_in_time_that_grows_with_their_keys() {
        let wide = |keys: usize| -> Vec<String> {
            (0..300)
                .map(|row| {
                    let members: Vec<String> = (0..keys)
                        .map(|key| format!(r#""k{key}":{}"#, row + key))
                        .collect();
                    format!("{{{}}}", members.join(","))
                })
                .collect()
        };
        let grows = grows_linearly(
            |keys| {
                let records = wide(keys);
                let records: Vec<&str> = records.iter().map(String::as_str).collect();
                assert!(columns(&records).is_some());
            },
            100,
        );

        assert!(
            grows,
            "four times the keys took eight times as long or more"
        );
    }

    #[test]
    fn records_that_share_few_fields_get_no_table() {
        let records: Vec<String> = (0..20)
            .map(|i| format!("{{ \"id\": {i}, \"field_{i}\": \"value {i}\" }}"))
            .collect();
        let json = format!("[\n  {}\n]", records.join(",\n  "));
        let pretty = format!("{json}{}", " ".repeat(400));

        assert_eq!(
            shorter(&pretty),
            Some(minify(&json)),
            "a table of mostly absent cells is longer than the records"
        );
    }

    #[test]
    fn a_view_that_saves_too_little_or_text_that_is_not_json_gives_none() {
        assert_eq!(shorter(&orders(1)), None, "one record saves too little");
        assert_eq!(shorter("not json [1, 2]"), None);
        assert_eq!(shorter(r#"{"a": "unterminated"#), None);
    }

    #[test]
    fn a_key_that_needs_quotes_keeps_the_whole_answer_as_json() {
        let json = orders(10).replace("\"has_more\"", "\"has.more\"");
        let view = shorter(&json).unwrap();

        assert_eq!(view, minify(&json));
    }

    #[test]
    fn values_with_brackets_colons_nesting_and_unicode_decode_back_exactly() {
        let records: Vec<String> = (0..12)
            .map(|i| {
                format!(
                    "{{ \"id\": {i}, \"text\": \"a: [b], {{c}} \\\"q\\\" é {i}\", \
                     \"meta\": {{ \"tags\": [ \"x\", {{ \"y\": null }} ], \"n\": {i}e3 }}, \
                     \"empty\": [ ], \"flag\": true }}"
                )
            })
            .collect();
        let json = format!(
            "{{ \"data\": [ {} ], \"note\": \"line\\nnext: done\" }}",
            records.join(", ")
        );
        let view = shorter(&json).unwrap();

        assert!(
            view.contains("data[12]{id,text,meta.tags,meta.n,empty,flag}"),
            "{view}"
        );
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    #[test]
    fn a_list_inside_nested_objects_gets_a_table_at_its_path_and_decodes_back() {
        let regions: Vec<String> = (0..48)
            .map(|i| {
                format!("{{\"region_id\": \"xx-east-{i}\", \"region_long_name\": \"Region {i}\"}}")
            })
            .collect();
        let json = format!("{{\"content\": {{\"result\": [{}]}}}}", regions.join(", "));
        let view = shorter(&json).unwrap();

        assert!(
            view.contains("\ncontent.result[48]{region_id,region_long_name}\n"),
            "{view}"
        );
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    #[test]
    fn minify_keeps_the_whitespace_inside_strings() {
        assert_eq!(
            minify("{ \"a b\" : [ 1 , \"c\\\" d\" ] }"),
            "{\"a b\":[1,\"c\\\" d\"]}"
        );
    }

    #[test]
    fn a_view_that_does_not_decode_back_is_not_printed() {
        let duplicate: Vec<String> = (0..30)
            .map(|i| format!("{{\"a\": 1, \"a\": {i}, \"note\": \"same text for all\"}}"))
            .collect();
        let duplicate = format!("[{}]", duplicate.join(", "));
        let shown = shorter(&duplicate);
        assert!(
            shown
                .as_deref()
                .is_none_or(|view| !view.contains("[table of the JSON")),
            "{shown:?}"
        );
    }

    #[test]
    fn a_member_named_like_a_view_word_still_decodes_back() {
        let json = orders(10).replacen("{\n", "{\n  \"inside\": 1,\n", 1);
        let view = shorter(&json).unwrap();

        assert!(view.contains("\ninside: 1\n"), "{view}");
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    /// `{"data": {"p0": {...}, ...}}`: pipelines keyed by name, each with nested
    /// objects, as a health check returns.
    fn pipelines(count: usize) -> String {
        let members: Vec<String> = (0..count)
            .map(|i| {
                format!(
                    "\"pipeline-{i}\": {{\"enabled\": true, \"badge\": \"green\", \
                     \"healthMetrics\": {{\"failedBuilds\": {i}, \"stuck\": {}, \"blocked\": false}}, \
                     \"info\": {{\"owner\": \"team-{}\"}}}}",
                    i * 2,
                    i % 3
                )
            })
            .collect();
        format!("{{\"data\": {{{}}}}}", members.join(", "))
    }

    #[test]
    fn members_keyed_by_name_get_a_table_with_the_nested_objects_as_columns() {
        let json = pipelines(28);
        let view = shorter(&json).unwrap();

        assert!(
            view.contains(
                "\ndata{28}{enabled,badge,healthMetrics.failedBuilds,healthMetrics.stuck,\
                 healthMetrics.blocked,info.owner} same {\"enabled\":true,\"badge\":\"green\",\
                 \"healthMetrics.blocked\":false}\n\"pipeline-0\":[0,0,\"team-0\"]\n"
            ),
            "{view}"
        );
        assert_eq!(decode(&view), Some(minify(&json)));
        assert!(
            view.len() * 3 < json.len(),
            "{} of {}",
            view.len(),
            json.len()
        );
    }

    #[test]
    fn fewer_members_than_the_least_keyed_table_stay_as_json() {
        let json = pipelines(MIN_KEYED - 1);

        assert!(whole_blocks(&minify(&json)).is_none());
        assert!(whole_blocks(&minify(&pipelines(MIN_KEYED))).is_some());
    }

    #[test]
    fn a_list_at_any_depth_gets_a_table_at_its_path() {
        let rows = |name: &str| -> String {
            let records: Vec<String> = (0..12)
                .map(|i| {
                    format!("{{\"{name}\": {i}, \"state\": \"open\", \"note\": \"text {i}\"}}")
                })
                .collect();
            format!("[{}]", records.join(", "))
        };
        let json = format!(
            "{{\"summary\": {{\"tests\": {}, \"deployments\": {{\"items\": {}}}}}, \"total\": 24}}",
            rows("a"),
            rows("b")
        );
        let view = shorter(&json).unwrap();

        assert!(
            view.contains("\nsummary.tests[12]{a,state,note} same {\"state\":\"open\"}\n"),
            "{view}"
        );
        assert!(
            view.contains(
                "\nsummary.deployments.items[12]{b,state,note} same {\"state\":\"open\"}\n"
            ),
            "{view}"
        );
        assert!(view.ends_with("\ntotal: 24"), "{view}");
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    #[test]
    fn a_view_within_a_budget_cuts_rows_from_the_largest_table_and_counts_them() {
        let json = orders(200);
        let within = within(&json, 3_000).unwrap();

        assert!(
            within.view.chars().count() <= 3_000,
            "{}",
            within.view.chars().count()
        );
        assert!(within.cut);
        let kept = within
            .view
            .lines()
            .filter(|line| line.starts_with("[1"))
            .count();
        assert!(
            within
                .view
                .contains(&format!("\n… and {} more records of orders\n", 200 - kept)),
            "{}",
            within.view
        );
        assert!(
            within.view.ends_with("\nhas_more: false"),
            "{}",
            within.view
        );
    }

    #[test]
    fn a_key_with_a_space_or_a_colon_gets_a_table_at_its_path_and_decodes_back() {
        let records: Vec<String> = (0..30)
            .map(|i| format!("{{\"id\": {i}, \"state\": \"open\", \"title\": \"item {i}\"}}"))
            .collect();
        let json = format!(
            "{{\"result set\": {{\"aws:Context\": [{}]}}}}",
            records.join(", ")
        );
        let view = shorter(&json).unwrap();

        assert!(
            view.contains(
                "\nresult set.aws:Context[30]{id,state,title} same {\"state\":\"open\"}\n"
            ),
            "{view}"
        );
        assert_eq!(decode(&view), Some(minify(&json)));
    }

    #[test]
    fn many_small_tables_are_cut_in_time_that_grows_with_their_number() {
        let members: Vec<String> = (0..20_000)
            .map(|i| format!("\"k{i}\":[{{\"a\":{i},\"b\":\"x\"}},{{\"a\":{i},\"b\":\"y\"}}]"))
            .collect();
        let json = format!("{{{}}}", members.join(","));

        let started = std::time::Instant::now();
        let fitted = within(&json, 3_000);

        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        assert!(
            fitted.is_none(),
            "even with each table cut to its header it is over the budget"
        );
    }

    #[test]
    fn a_view_within_a_budget_fills_it() {
        let within = within(&orders(200), 3_000).unwrap();

        assert!(
            within.view.chars().count() > 2_900,
            "{}",
            within.view.chars().count()
        );
    }

    #[test]
    fn a_view_within_a_budget_that_it_fits_whole_is_not_cut() {
        let json = orders(10);
        let within = within(&json, 20_000).unwrap();

        assert!(!within.cut);
        assert_eq!(Some(within.view), shorter(&json));
    }

    #[test]
    fn a_budget_smaller_than_the_tables_headers_gives_no_view() {
        assert!(within(&orders(200), 200).is_none());
        assert!(within(r#"{"a": "no table"}"#, 5_000).is_none());
    }

    #[test]
    fn a_table_cut_from_the_largest_keeps_the_smaller_ones_whole() {
        let big = orders(200);
        let small: Vec<String> = (0..12)
            .map(|i| format!("{{\"n\": {i}, \"k\": \"v\"}}"))
            .collect();
        let json = big.replacen(
            "{\n",
            &format!("{{\n  \"small\": [{}],\n", small.join(",")),
            1,
        );

        let view = within(&json, 4_000).unwrap().view;

        assert!(view.contains("\nsmall[12]{n,k}"), "{view}");
        assert!(!view.contains("more records of small"), "{view}");
        assert!(view.contains("more records of orders"), "{view}");
    }

    proptest! {
        #[test]
        fn minify_of_any_json_gives_its_compact_text(value in json_value()) {
            let pretty = serde_json::to_string_pretty(&value).unwrap();
            prop_assert_eq!(minify(&pretty), value.to_string());
        }

        #[test]
        fn members_keyed_by_name_get_a_table_that_decodes_back(
            records in records(MIN_KEYED..14),
            wrappers in prop::collection::vec("[a-z]{1,6}", 0..3),
        ) {
            let mut answer = Value::Object(
                records
                    .into_iter()
                    .enumerate()
                    .map(|(i, record)| (format!("key{i}"), record))
                    .collect(),
            );
            for key in wrappers {
                answer = Value::Object([(key, answer)].into_iter().collect());
            }
            let compact = answer.to_string();
            let blocks = whole_blocks(&compact);
            prop_assert!(blocks.is_some(), "no table for {compact}");
            prop_assert_eq!(blocks.map(|b| render(&b)).as_deref().and_then(decode), Some(compact));
        }

        #[test]
        fn records_with_the_same_bare_keys_get_a_table_that_decodes_back(
            records in records(2..8),
            // Not `total`, so that the list keeps its own member.
            name in proptest::option::of("[a-z]{1,4}"),
            wrappers in prop::collection::vec("[a-z]{1,6}", 0..3),
        ) {
            let mut answer = Value::from(records);
            if let Some(name) = name {
                answer = Value::Object([(name, answer), ("total".into(), Value::from(1))].into_iter().collect());
            }
            for key in wrappers {
                answer = Value::Object([(key, answer)].into_iter().collect());
            }
            let compact = answer.to_string();
            let view = whole_blocks(&compact).map(|blocks| render(&blocks));
            prop_assert!(view.is_some(), "no table for {compact}");
            prop_assert_eq!(view.as_deref().and_then(decode), Some(compact));
        }

        #[test]
        fn records_that_lack_some_fields_get_a_table_that_decodes_back(
            records in records(2..8),
            drops in prop::collection::vec(proptest::option::of(1..5usize), 8),
        ) {
            // Each record keeps its first field and loses at most one other,
            // so at most half of the cells are absent and a table is made.
            let records: Vec<Value> = records
                .into_iter()
                .zip(drops)
                .map(|(record, drop)| {
                    let Value::Object(members) = record else { return record };
                    let kept: serde_json::Map<String, Value> = members
                        .into_iter()
                        .enumerate()
                        .filter(|(i, _)| Some(*i) != drop)
                        .map(|(_, member)| member)
                        .collect();
                    Value::Object(kept)
                })
                .collect();
            let compact = Value::from(records).to_string();
            let view = whole_blocks(&compact).map(|blocks| render(&blocks));
            prop_assert!(view.is_some(), "no table for {compact}");
            prop_assert_eq!(view.as_deref().and_then(decode), Some(compact));
        }
    }
}
