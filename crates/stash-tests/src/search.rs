use std::fs;

use serde_json::Value;

use crate::fixture;
use crate::mount::{MEMORY, Mount, SOURCE};

pub fn path(scope: &str) -> String {
    format!("/{MEMORY}/{SOURCE}/{scope}")
}

pub fn json(mount: &Mount, path: &str, query: &str) -> Value {
    let out = mount.cli_bare(&["search", mount.name(), query, "--path", path, "--json"]);
    assert_eq!(
        out.code,
        0,
        "stash search {path} failed:\n{}\n--- mount log ---\n{}",
        out.text,
        mount.log()
    );
    serde_json::Deserializer::from_str(&out.text)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            panic!(
                "no json from stash search {path}:\n{}\n--- mount log ---\n{}",
                out.text,
                mount.log()
            )
        })
}

pub fn hit_paths(report: &Value) -> Vec<String> {
    report["results"][0]["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit["path"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub fn bodies(report: &Value) -> Vec<String> {
    hit_paths(report)
        .iter()
        .map(|path| fs::read_to_string(path).unwrap_or_default())
        .collect()
}

/// Assert that each hit has a preview, and that the preview is the one that
/// `rule` makes from the text of the hit's own file: the file before its
/// metadata block ([`fixture::body`]). The caller gives the rule of the kind,
/// for example `stash_backend::preview`, so the check does not copy it. A
/// preview made from other text (another record, or another passage) fails it.
pub fn assert_previews_match_files(report: &Value, rule: impl Fn(&str) -> String) {
    let hits = report["results"][0]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !hits.is_empty(),
        "the search returned no hits to preview\n{report:#}"
    );
    for hit in &hits {
        let path = hit["path"].as_str().unwrap_or_default();
        let preview = hit["preview"].as_str().unwrap_or_default();
        let bytes = fs::read(path).unwrap_or_else(|e| panic!("read hit {path}: {e}"));
        assert!(!preview.is_empty(), "hit {path} has no preview\n{report:#}");
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(
            preview,
            rule(fixture::body(&text)),
            "the preview of {path} is not the preview of its file"
        );
    }
}

/// Whether each piece of each line of `preview` between the `…` marks is text
/// of `file`, with the whitespace of both collapsed.
pub fn quotes(file: &str, preview: &str) -> bool {
    let file = file.split_whitespace().collect::<Vec<_>>().join(" ");
    preview
        .lines()
        .flat_map(|line| line.split('…'))
        .map(|piece| piece.split_whitespace().collect::<Vec<_>>().join(" "))
        .all(|piece| piece.is_empty() || file.contains(&piece))
}

/// Assert that each hit has a preview, and that each piece of each preview
/// line between the `…` marks is text of the hit's own file. The check
/// does not copy the budget of a rank or the choice of the excerpt, so it stays
/// valid when either changes. A piece of another passage fails it.
pub fn assert_previews_quote_their_files(report: &Value) {
    let hits = report["results"][0]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !hits.is_empty(),
        "the search returned no hits to preview\n{report:#}"
    );
    for hit in &hits {
        let path = hit["path"].as_str().unwrap_or_default();
        let preview = hit["preview"].as_str().unwrap_or_default();
        assert!(!preview.is_empty(), "hit {path} has no preview\n{report:#}");
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("read hit {path}: {e}"));
        assert!(
            quotes(&text, preview),
            "the preview of {path} has text that is not in its file: {preview:?}"
        );
    }
}
