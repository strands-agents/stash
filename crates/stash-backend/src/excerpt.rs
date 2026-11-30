//! BM25 excerpts of long, unstructured text, for the previews of the knowledge
//! base, web search, and the notes in a memory source. Long MCP tool output is
//! a planned user, so this code is shared and is not code of one kind.
//!
//! The units, the scoring and the selection are the extractor of the tested
//! `bm25-full-150-100` arm. The stopwords (NLTK English) and the stemmer
//! (Snowball English) come from crates. `the_excerpts_match_the_reference_extractor`
//! pins the output to the reference.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use rust_stemmers::{Algorithm, Stemmer};

use serde::{Deserialize, Serialize};

const K1: f64 = 1.2;
const B: f64 = 0.75;
const PIVOT_TOKENS: f64 = 20.0;
const MAX_QUERY_TERMS: usize = 16;
const MAX_UNIT_CHARS: usize = 280;
const GAP: &str = " … ";
/// Marks the text that [`truncate`] leaves out at its end.
const CUT: &str = " …";

/// The stems of a query, in query order, each with its IDF over the texts of
/// one response. A template sees one record at a time, so a kind makes this
/// once for the response and gives it to each record as a field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryTerms {
    terms: Vec<(String, f64)>,
}

impl QueryTerms {
    pub fn new(query: &str, corpus: &[&str]) -> Self {
        let mut seen = HashSet::new();
        let ordered: Vec<String> = tokens(query)
            .into_iter()
            .filter(|t| !is_stopword(t))
            .map(|t| stem(&t))
            .filter(|t| seen.insert(t.clone()))
            .collect();

        let docs: Vec<HashSet<String>> = corpus
            .iter()
            .map(|text| tokens(text).iter().map(|t| stem(t)).collect())
            .collect();
        let n = docs.len().max(1) as f64;
        let mut terms: Vec<(String, f64)> = ordered
            .into_iter()
            .map(|term| {
                let df = docs.iter().filter(|doc| doc.contains(&term)).count() as f64;
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                (term, idf)
            })
            .collect();

        if terms.len() > MAX_QUERY_TERMS {
            let mut by_idf = terms.clone();
            by_idf.sort_by(|a, b| b.1.total_cmp(&a.1));
            let keep: HashSet<String> = by_idf
                .into_iter()
                .take(MAX_QUERY_TERMS)
                .map(|(term, _)| term)
                .collect();
            terms.retain(|(term, _)| keep.contains(term));
        }
        QueryTerms { terms }
    }

    fn weights(&self) -> HashMap<&str, f64> {
        self.terms.iter().map(|(t, w)| (t.as_str(), *w)).collect()
    }

    fn contains(&self, stem: &str) -> bool {
        self.terms.iter().any(|(t, _)| t == stem)
    }
}

/// The units of `text` that match `terms` best, in about `budget` characters,
/// in document order. The `"… "` at the start and the `" …"` at the end are not
/// counted in `budget`.
/// If the BM25 pass panics, the excerpt is the opening of the text
/// ([`truncate`]), so a preview never fails because of the excerpt.
pub fn excerpt(terms: &QueryTerms, text: &str, budget: usize) -> String {
    guarded(text, budget, || extract(terms, text, budget))
}

fn guarded(text: &str, budget: usize, pass: impl FnOnce() -> String) -> String {
    catch_unwind(AssertUnwindSafe(pass)).unwrap_or_else(|_| {
        tracing::warn!("the BM25 excerpt failed; the preview is the opening of the text");
        truncate(text, budget)
    })
}

fn extract(terms: &QueryTerms, text: &str, budget: usize) -> String {
    let collapsed = collapse(text);
    if collapsed.chars().count() <= budget {
        return collapsed;
    }
    let units = segment(text);
    let weights = terms.weights();
    let mut picked: Vec<usize> = Vec::new();
    let mut used = 0usize;

    loop {
        let scored = units
            .iter()
            .enumerate()
            .filter(|(i, _)| !picked.contains(i))
            .map(|(i, unit)| (i, unit, score(unit, &weights)))
            .filter(|(_, _, s)| *s > 0.0);
        if picked.is_empty() {
            let Some((index, unit, _)) = scored.max_by(|a, b| a.2.total_cmp(&b.2)) else {
                break;
            };
            if unit.chars > budget {
                return window_around(unit, terms, budget);
            }
            used = unit.chars;
            picked.push(index);
            continue;
        }
        // The reference counts the gap in bytes (5), not in characters (3).
        let Some((index, unit, _)) = scored
            .filter(|(_, unit, _)| used + GAP.len() + unit.chars <= budget)
            .max_by(|a, b| a.2.total_cmp(&b.2))
        else {
            break;
        };
        used += GAP.len() + unit.chars;
        picked.push(index);
    }

    if picked.is_empty() {
        return lead(&units, &collapsed, budget);
    }
    render(&units, picked)
}

/// The opening of `text` on one line, in at most `budget` characters. A cut
/// ends after a whole word, with [`CUT`], which counts in the budget. A first
/// word longer than the room is cut.
pub fn truncate(text: &str, budget: usize) -> String {
    let line = collapse(text);
    if line.chars().count() <= budget {
        return line;
    }
    if budget < CUT.chars().count() {
        return line.chars().take(budget).collect();
    }
    let room = budget - CUT.chars().count();
    let mut out = String::new();
    let mut len = 0;
    for word in line.split(' ') {
        let width = word.chars().count();
        let space = usize::from(len > 0);
        if len + space + width > room {
            if len == 0 {
                out = word.chars().take(room).collect();
            }
            break;
        }
        if space == 1 {
            out.push(' ');
        }
        out.push_str(word);
        len += space + width;
    }
    format!("{out}{CUT}")
}

#[derive(Clone, Debug)]
struct Unit {
    text: String,
    chars: usize,
    stems: Vec<String>,
}

fn score(unit: &Unit, weights: &HashMap<&str, f64>) -> f64 {
    // A float sum changes in its last bits with its order, and the order of a
    // `HashMap` changes with each map, so the terms add up in a fixed order.
    let mut tf: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
    for stem in &unit.stems {
        if let Some(&weight) = weights.get(stem.as_str()) {
            tf.entry(stem.as_str()).or_insert((weight, 0)).1 += 1;
        }
    }
    let len = unit.stems.len() as f64;
    tf.values()
        .map(|&(weight, n)| {
            let n = n as f64;
            weight * n * (K1 + 1.0) / (n + K1 * (1.0 - B + B * len / PIVOT_TOKENS))
        })
        .sum()
}

fn render(units: &[Unit], mut picked: Vec<usize>) -> String {
    picked.sort_unstable();
    let mut out = String::new();
    if picked.first().is_some_and(|&first| first > 0) {
        out.push_str("… ");
    }
    let mut previous: Option<usize> = None;
    for &i in &picked {
        let Some(unit) = units.get(i) else { continue };
        if let Some(previous) = previous {
            out.push_str(if i == previous + 1 { " " } else { GAP });
        }
        out.push_str(&unit.text);
        previous = Some(i);
    }
    if picked.last().is_some_and(|&last| last + 1 < units.len()) {
        out.push_str(" …");
    }
    out
}

/// No unit matches: the whole units at the start that fit.
fn lead(units: &[Unit], collapsed: &str, budget: usize) -> String {
    let mut out = String::new();
    let mut len = 0;
    for unit in units {
        let extra = usize::from(len > 0);
        if len + extra + unit.chars > budget {
            break;
        }
        if extra == 1 {
            out.push(' ');
        }
        out.push_str(&unit.text);
        len += extra + unit.chars;
    }
    if out.is_empty() {
        return truncate(collapsed, budget);
    }
    out.push_str(" …");
    out
}

/// The words around the first query term of a unit that is longer than
/// `budget`, with about twice as many words after the term as before it.
fn window_around(unit: &Unit, terms: &QueryTerms, budget: usize) -> String {
    let words: Vec<&str> = unit.text.split(' ').collect();
    let width = |i: usize| words.get(i).map_or(0, |w| w.chars().count());
    let focus = words
        .iter()
        .position(|w| tokens(w).iter().any(|t| terms.contains(&stem(t))))
        .unwrap_or(0);
    let lead_mark = if focus > 0 { "… " } else { "" };
    // The reference shows a word longer than the budget whole. A long token
    // (a URL, base64) would then fill the preview, so it is cut.
    if width(focus) > budget {
        let word = words.get(focus).copied().unwrap_or_default();
        return format!("{lead_mark}{}", truncate(word, budget));
    }
    let mut lo = focus;
    let mut hi = focus + 1;
    let mut len = width(focus);
    loop {
        let mut grew = false;
        if hi < words.len() && len + 1 + width(hi) <= budget {
            len += 1 + width(hi);
            hi += 1;
            grew = true;
        }
        if lo > 0 && hi - focus > (focus - lo) * 2 && len + 1 + width(lo - 1) <= budget {
            lo -= 1;
            len += 1 + width(lo);
            grew = true;
        }
        if !grew {
            break;
        }
    }
    let mut out = String::new();
    if lo > 0 {
        out.push_str("… ");
    }
    out.push_str(&words.get(lo..hi).unwrap_or_default().join(" "));
    if hi < words.len() {
        out.push_str(" …");
    }
    out
}

/// Headings, list items and table rows are units, with their marks, so that
/// each unit is text of the file. A paragraph is split into sentences.
fn segment(text: &str) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut paragraph = String::new();
    let flush = |paragraph: &mut String, units: &mut Vec<Unit>| {
        for sentence in sentences(paragraph) {
            push_unit(units, &sentence);
        }
        paragraph.clear();
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            flush(&mut paragraph, &mut units);
        } else if line.starts_with(['#', '-', '*', '|', '+']) || starts_numbered(line) {
            flush(&mut paragraph, &mut units);
            push_unit(&mut units, line);
        } else {
            if !paragraph.is_empty() {
                paragraph.push(' ');
            }
            paragraph.push_str(line);
        }
    }
    flush(&mut paragraph, &mut units);
    units
}

fn starts_numbered(line: &str) -> bool {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    digits > 0
        && line
            .chars()
            .nth(digits)
            .is_some_and(|c| matches!(c, '.' | ')'))
}

fn push_unit(units: &mut Vec<Unit>, text: &str) {
    let text = collapse(text);
    if text.is_empty() {
        return;
    }
    for piece in split_long(&text) {
        let stems = tokens(&piece).iter().map(|t| stem(t)).collect();
        units.push(Unit {
            chars: piece.chars().count(),
            text: piece,
            stems,
        });
    }
}

fn sentences(paragraph: &str) -> Vec<String> {
    let chars: Vec<char> = paragraph.chars().collect();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..chars.len() {
        let (Some(&mark), Some(&space), Some(&next)) =
            (chars.get(i), chars.get(i + 1), chars.get(i + 2))
        else {
            continue;
        };
        let sentence = chars.get(start..=i).unwrap_or_default();
        if matches!(mark, '.' | '!' | '?')
            && space.is_whitespace()
            && (next.is_uppercase()
                || next.is_ascii_digit()
                || matches!(next, '"' | '\'' | '“' | '('))
            && !abbreviation(sentence)
        {
            out.push(sentence.iter().collect::<String>());
            start = i + 2;
        }
    }
    if let Some(rest) = chars.get(start..)
        && !rest.is_empty()
    {
        out.push(rest.iter().collect::<String>());
    }
    out
}

fn abbreviation(sentence: &[char]) -> bool {
    let word: String = sentence
        .iter()
        .rev()
        .skip(1)
        .take_while(|c| c.is_alphabetic())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    word.chars().count() == 1
        || matches!(
            word.as_str(),
            "Mr" | "Mrs" | "Ms" | "Dr" | "St" | "Jr" | "Sr" | "vs" | "No"
        )
}

fn split_long(text: &str) -> Vec<String> {
    if text.chars().count() <= MAX_UNIT_CHARS {
        return vec![text.to_string()];
    }
    let mut pieces = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        if !current.is_empty()
            && current.chars().count() + 1 + word.chars().count() > MAX_UNIT_CHARS
        {
            pieces.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The NLTK English list, and the words of the tested arm's list that it does
/// not have. The default list of the crate (ISO) also holds content words, such
/// as "system", which would drop query terms.
fn is_stopword(token: &str) -> bool {
    matches!(token, "also" | "could" | "please" | "would")
        || stop_words::lookup("en").is_some_and(|words| words.contains(&token))
}

/// The words of `text` that are not stopwords: its lowercase tokens, in order,
/// each once, of two to [`MAX_KEYWORD_CHARS`] characters.
pub fn keywords(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    tokens(text)
        .into_iter()
        .filter(|t| !is_stopword(t))
        .filter(|t| (2..=MAX_KEYWORD_CHARS).contains(&t.chars().count()))
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/// The longest keyword, so that a long token such as a hash is not one.
const MAX_KEYWORD_CHARS: usize = 32;

/// The Snowball English (Porter2) stem of a lowercase token.
fn stem(token: &str) -> String {
    Stemmer::create(Algorithm::English).stem(token).into_owned()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn stems(terms: &QueryTerms) -> Vec<&str> {
        terms.terms.iter().map(|(t, _)| t.as_str()).collect()
    }

    #[test]
    fn the_forms_of_a_word_share_one_stem() {
        let terms = QueryTerms::new("crossing crossings crossed cross queries query", &[]);
        assert_eq!(stems(&terms), ["cross", "queri"]);
    }

    #[test]
    fn a_long_query_keeps_its_rarest_terms_in_query_order() {
        let words: Vec<String> = (0..20).map(|i| format!("w{i:02}")).collect();
        let query = words.join(" ");
        // w00..w03 are in every text, so their IDF is the lowest.
        let common = "w00 w01 w02 w03";
        let terms = QueryTerms::new(&query, &[common, common, &query]);
        let kept = stems(&terms);
        assert_eq!(kept.len(), MAX_QUERY_TERMS);
        assert_eq!(kept.first(), Some(&"w04"));
        assert_eq!(kept.last(), Some(&"w19"));
    }

    #[test]
    fn a_picked_heading_keeps_its_marks_so_the_excerpt_is_text_of_the_file() {
        let text = "Opening filler sentence of the passage. A zebra sentence ends here.\n\n\
                    ## Zebra rules\n\nA zebra crossing is a road marking. Closing filler words.";
        let terms = QueryTerms::new("zebra crossing", &[text]);
        let got = excerpt(&terms, text, 100);
        assert_eq!(
            got,
            "… A zebra sentence ends here. ## Zebra rules A zebra crossing is a road marking. …"
        );
        let file = collapse(text);
        for piece in got.split('…').map(str::trim).filter(|p| !p.is_empty()) {
            assert!(file.contains(piece), "{piece:?} is not in the file");
        }
    }

    #[test]
    fn the_keywords_of_a_text_leave_out_stopwords_and_repeats_and_keep_the_order() {
        assert_eq!(
            keywords("What health conditions, or medications does she have? Health!"),
            ["health", "conditions", "medications"]
        );
        assert_eq!(
            keywords("kafka consumer retry backoff"),
            ["kafka", "consumer", "retry", "backoff"]
        );
        let hash = "a".repeat(MAX_KEYWORD_CHARS + 1);
        assert!(keywords(&format!("deploy {hash}")) == ["deploy"]);
        assert_eq!(keywords("the 8-minute rule"), ["minute", "rule"]);
    }

    #[test]
    fn stopwords_are_not_query_terms() {
        let terms = QueryTerms::new("what is the zebra", &[]);
        assert_eq!(stems(&terms), ["zebra"]);
        let polite = QueryTerms::new("could you please also explain zebra", &[]);
        assert_eq!(stems(&polite), ["explain", "zebra"]);
        // The ISO list of the crate holds "system" and "information".
        let content = QueryTerms::new("what is the system information", &[]);
        assert_eq!(stems(&content), ["system", "inform"]);
    }

    /// The reference counts the gap as its 5 bytes, not its 3 characters. The
    /// two picks need 100 characters with a 3-character gap, so only one fits a
    /// budget of 100. The expected text is the reference output.
    #[test]
    fn a_later_pick_counts_the_gap_in_bytes_as_the_reference_does() {
        let body = "Zebra crossings appear on many busy city streets. \
                    Unrelated filler words fill this middle sentence. \
                    A zebra crossing gives walkers the right of way. More filler ends it.";
        let terms = QueryTerms::new("zebra crossing", &[body]);
        assert_eq!(
            excerpt(&terms, body, 100),
            "Zebra crossings appear on many busy city streets. …"
        );
    }

    #[test]
    fn the_excerpt_picks_the_matching_sentence_over_the_opening() {
        let body = "Opening sentence about nothing. Another opening sentence of filler. \
                    The zebra walked into town at noon. Closing sentence of the chunk, with a few extra words.";
        let terms = QueryTerms::new("zebra", &[body]);
        assert_eq!(
            excerpt(&terms, body, 100),
            "… The zebra walked into town at noon. …"
        );
    }

    #[test]
    fn a_text_that_fits_its_budget_is_whole_on_one_line() {
        let terms = QueryTerms::new("zebra", &[]);
        assert_eq!(
            excerpt(&terms, "A short\n\nzebra note.", 100),
            "A short zebra note."
        );
    }

    #[test]
    fn a_text_with_no_match_shows_the_whole_units_at_its_start() {
        let body = "Completely unrelated text about harbours and tides. Nothing here matches. \
                    Another sentence about sailing boats and ropes. Yet another about weather forecasts.";
        let terms = QueryTerms::new("zebra", &[body]);
        assert_eq!(
            excerpt(&terms, body, 150),
            "Completely unrelated text about harbours and tides. Nothing here matches. \
             Another sentence about sailing boats and ropes. …"
        );
    }

    #[test]
    fn a_word_longer_than_the_budget_is_cut_to_the_budget() {
        let word = format!("zebra-{}", "x".repeat(300));
        let terms = QueryTerms::new("zebra", &[&word]);
        let got = excerpt(&terms, &word, 100);
        assert_eq!(got, truncate(&word, 100));
        assert_eq!(got.chars().count(), 100);
        // With no match, the same cut.
        let blob = "x".repeat(2000);
        assert_eq!(excerpt(&terms, &blob, 150), truncate(&blob, 150));
    }

    #[test]
    fn a_failed_pass_gives_the_opening_of_the_text() {
        let text = "word ".repeat(100);
        let got = guarded(&text, 50, || panic!("the pass failed"));
        assert_eq!(got, truncate(&text, 50));
    }

    #[test]
    fn a_cut_ends_after_a_whole_word_and_its_mark_counts_in_the_budget() {
        let got = truncate(&"word ".repeat(40), 100);
        assert_eq!(got, format!("{} …", vec!["word"; 19].join(" ")));
        assert_eq!(got.chars().count(), 96);
        assert!(truncate(&"word ".repeat(40), 98).chars().count() <= 98);
        assert_eq!(
            truncate(&"word\n\n".repeat(40), 100),
            got,
            "a cut is on one line"
        );
        assert_eq!(truncate(&"a".repeat(100), 100), "a".repeat(100));
    }

    #[test]
    fn a_first_word_longer_than_the_budget_is_cut() {
        let url = format!("https://example.com/{}", "x".repeat(200));
        let got = truncate(&format!("{url} is the link."), 100);
        assert_eq!(got.chars().count(), 100);
        assert!(got.ends_with(" …") && url.starts_with(got.trim_end_matches(" …")));
    }

    #[test]
    fn query_terms_survive_the_trip_through_a_template_value() {
        let terms = QueryTerms::new("zebra crossings", &["a zebra"]);
        let value = minijinja::Value::from(minijinja::value::Serde(&terms));
        let back: QueryTerms = QueryTerms::deserialize(value).unwrap();
        assert_eq!(back, terms);
    }

    /// The texts of the reference's golden set, without the front matter and
    /// the `Source:` line that the reference removed from its files.
    fn golden_texts() -> Vec<String> {
        vec![
            "Zebra crossings are safe.".to_string(),
            "Filler sentence one is about nothing at all. Filler sentence two is also about nothing. The zebra crossing safety studies were run in 2019 by the city. Filler sentence four ends the chunk quietly.".to_string(),
            "Completely unrelated text about harbours and tides. Nothing here matches. Another sentence about sailing boats and ropes. Yet another about weather forecasts.".to_string(),
            "# Crossing safety\n\nIntro paragraph without the key words. Dr. Smith wrote it.\n\n- zebra stripes reduce accidents\n- unrelated bullet point about parking\n1. Safety studies show a drop in crashes near a zebra crossing.\n\nClosing paragraph with no match whatsoever, but quite a lot of extra words to push the length of the chunk above any small budget.".to_string(),
            format!("{} zebra crossing {}", "lorem ipsum dolor sit amet consectetur ".repeat(12), "adipiscing elit sed do eiusmod tempor ".repeat(12)),
            format!("Intro line here. zebra-{}", "x".repeat(300)),
        ]
    }

    /// The expected text was produced by the reference extractor
    /// (`bm25-full-150-100`, k-sweep @ 56d63fd) on these texts. Two
    /// differences: a heading keeps its `#`, and the reference shows the
    /// 306-character word of the last text whole.
    #[test]
    fn the_excerpts_match_the_reference_extractor() {
        let texts = golden_texts();
        let corpus: Vec<&str> = texts.iter().map(String::as_str).collect();
        let terms = QueryTerms::new("zebra crossing safety studies", &corpus);
        let long_word = format!("zebra-{}", "x".repeat(300));
        let at_150 = [
            "Zebra crossings are safe.",
            "… The zebra crossing safety studies were run in 2019 by the city. …",
            "Completely unrelated text about harbours and tides. Nothing here matches. Another sentence about sailing boats and ropes. …",
            "# Crossing safety … - zebra stripes reduce accidents … 1. Safety studies show a drop in crashes near a zebra crossing. …",
            "… consectetur lorem ipsum dolor sit amet consectetur zebra crossing adipiscing elit sed do eiusmod tempor adipiscing elit sed do eiusmod tempor",
        ];
        let at_100 = [
            "Zebra crossings are safe.",
            "… The zebra crossing safety studies were run in 2019 by the city. …",
            "Completely unrelated text about harbours and tides. Nothing here matches. …",
            "# Crossing safety … 1. Safety studies show a drop in crashes near a zebra crossing. …",
            "… ipsum dolor sit amet consectetur zebra crossing adipiscing elit sed do eiusmod tempor adipiscing …",
        ];
        for (i, text) in texts.iter().take(5).enumerate() {
            assert_eq!(excerpt(&terms, text, 150), at_150[i], "150, text {i}");
            assert_eq!(excerpt(&terms, text, 100), at_100[i], "100, text {i}");
        }
        assert_eq!(excerpt(&terms, &texts[5], 150), truncate(&long_word, 150));
        assert_eq!(excerpt(&terms, &texts[5], 100), truncate(&long_word, 100));
    }

    /// Text from the parts that the segmenter treats apart: query words,
    /// stopwords, sentence ends, abbreviations, list and heading starts, a word
    /// longer than a unit, and characters of more than one byte.
    fn prose() -> impl Strategy<Value = String> {
        let words = [
            "zebra",
            "crossing",
            "crossings",
            "safety",
            "studies",
            "the",
            "and",
            "of",
            "harbour",
            "tides",
            "parking",
            "Smith",
            "café",
            "e\u{301}",
            "日本",
        ];
        let breaks = [
            " ", " ", ". ", "! ", "? ", ", ", "\n", "\n\n", "\n- ", "\n1. ", "\n# ", " Dr. ",
            " e.g. ",
        ];
        let part = prop_oneof![
            6 => prop::sample::select(words.to_vec()).prop_map(str::to_string),
            6 => prop::sample::select(breaks.to_vec()).prop_map(str::to_string),
            1 => prop::collection::vec(prop::char::range('a', 'z'), 30..320)
                .prop_map(String::from_iter),
        ];
        prop::collection::vec(part, 0..160).prop_map(|parts| parts.concat())
    }

    fn query_terms(text: &str) -> QueryTerms {
        let corpus = [text, "harbours and tides", "parking near a crossing"];
        // Many terms, so that a unit sums enough weights for their order to matter.
        QueryTerms::new(
            "zebra crossing safety studies harbour tides parking smith café 日本",
            &corpus,
        )
    }

    proptest! {
        #[test]
        fn an_excerpt_quotes_the_text_in_order_within_its_budget(
            text in prose(),
            budget in 0usize..400,
        ) {
            let out = extract(&query_terms(&text), &text, budget);
            let whole = collapse(&text);
            if whole.chars().count() <= budget {
                prop_assert_eq!(&out, &whole);
            }
            // The marks at the start and at the end are not counted in the budget.
            prop_assert!(out.chars().count() <= budget + 4, "{out:?}");
            let mut from = 0;
            for piece in out.split('…').map(str::trim).filter(|piece| !piece.is_empty()) {
                let at = whole.get(from..).and_then(|rest| rest.find(piece));
                prop_assert!(at.is_some(), "{piece:?} is not text of {whole:?} after byte {from}");
                from += at.unwrap_or_default() + piece.len();
            }
        }

        #[test]
        fn a_score_is_the_same_on_each_call(text in prose()) {
            let terms = query_terms(&text);
            let weights = terms.weights();
            for unit in segment(&text) {
                let first = score(&unit, &weights).to_bits();
                for _ in 0..8 {
                    prop_assert_eq!(score(&unit, &weights).to_bits(), first, "{:?}", unit.text);
                }
            }
        }

        #[test]
        fn a_truncation_is_the_opening_of_the_text_within_its_budget(
            text in prose(),
            budget in 0usize..200,
        ) {
            let out = truncate(&text, budget);
            prop_assert!(out.chars().count() <= budget, "{out:?}");
            let opening = out.strip_suffix(CUT).unwrap_or(&out);
            prop_assert!(collapse(&text).starts_with(opening), "{opening:?}");
        }

        #[test]
        fn an_excerpt_of_any_text_does_not_panic(
            chars in prop::collection::vec(any::<char>(), 0..600),
            budget in 0usize..400,
        ) {
            // `extract`, not `excerpt`: `excerpt` turns a panic into the opening.
            let text = String::from_iter(chars);
            extract(&query_terms(&text), &text, budget);
        }
    }
}
