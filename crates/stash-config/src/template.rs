//! Template variables: a `${name}` placeholder in a mount config, which `bind`
//! gives a value later.
//!
//! A config with a placeholder is never parsed into a [`MountConfig`]. When
//! each variable has a value, the daemon substitutes the text and parses it as
//! an untemplated config. So no code after the parse sees a placeholder.
//!
//! [`MountConfig`]: crate::MountConfig

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use crate::{ConfigError, Result};

/// The most distinct variables that one config can have. A mount waits until
/// each one has a value. `${actorId}` in five places counts as one.
pub const MAX_TEMPLATED_VALUES: usize = 10;

/// A `${name}` placeholder. A name has only letters, digits, `_`, and `-`.
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| crate::literal_regex(r"\$\{([A-Za-z0-9_-]+)\}"));

/// The distinct variables in `text`, sorted.
///
/// It refuses a malformed `${` and more than [`MAX_TEMPLATED_VALUES`]
/// variables, so a typo fails at `create` and does not leave a mount that never
/// starts. It reads the same string tokens as [`substitute`], so a `${name}` in
/// a comment is not a variable.
pub fn variables(text: &str) -> Result<BTreeSet<String>> {
    let mut vars = BTreeSet::new();
    for (_, value) in string_tokens(text)? {
        // Each `${` must start a placeholder, so `${actor id}` and `${a${b}` fail.
        for (at, _) in value.match_indices("${") {
            let rest = value.get(at..).unwrap_or_default();
            if PLACEHOLDER
                .find(rest)
                .is_none_or(|found| found.start() != 0)
            {
                return Err(ConfigError::validation(format!(
                    "malformed template placeholder in {value:?}; use ${{name}} with letters, digits, '_' or '-'"
                )));
            }
        }
        for capture in PLACEHOLDER.captures_iter(&value) {
            vars.insert(capture[1].to_string());
        }
    }
    if vars.len() > MAX_TEMPLATED_VALUES {
        return Err(ConfigError::validation(format!(
            "config has {} templated values; the maximum is {MAX_TEMPLATED_VALUES}",
            vars.len()
        )));
    }
    Ok(vars)
}

/// `text` with each `${name}` replaced by its value in `bindings`.
///
/// It rewrites in place only the string tokens that hold a placeholder, so each
/// other line stays as written and a later parse error names the line of the
/// file. Each rewritten token is a TOML string, so a value cannot add a key or
/// become a number, whatever characters it holds. A variable with no value in
/// `bindings` is an error.
pub fn substitute(text: &str, bindings: &BTreeMap<String, String>) -> Result<String> {
    let mut missing = BTreeSet::new();
    let mut out = String::with_capacity(text.len());
    let mut written = 0;
    for (span, value) in string_tokens(text)? {
        if !PLACEHOLDER.is_match(&value) {
            continue;
        }
        let Some(before) = text.get(written..span.start) else {
            continue;
        };
        let filled = PLACEHOLDER.replace_all(&value, |caps: &regex::Captures| {
            match bindings.get(&caps[1]) {
                Some(value) => value.clone(),
                None => {
                    missing.insert(caps[1].to_string());
                    String::new()
                }
            }
        });
        out.push_str(before);
        out.push_str(&toml::Value::String(filled.into_owned()).to_string());
        written = span.end;
    }
    out.push_str(text.get(written..).unwrap_or_default());
    if !missing.is_empty() {
        return Err(ConfigError::validation(format!(
            "cannot substitute: unbound template variables {}",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(out)
}

/// Whether `value` holds a `${name}` placeholder. Such a value is checked when
/// the last variable of its config has a value.
pub fn holds_variable(value: &str) -> bool {
    PLACEHOLDER.is_match(value)
}

/// Refuse a value that is almost always a mistake. A value is fixed when the
/// mount starts, so a mistake in the last value stays until the mount is
/// deleted.
///
/// [`substitute`] writes any value safely as a TOML string, so this check is not
/// for safety. It refuses an empty value, which is usually an unset shell
/// variable (`--set actorId=$ACTOR_ID`). It also refuses a line break or another
/// control character.
pub fn validate_value(var: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(ConfigError::validation(format!(
            "template value for {var:?} is empty"
        )));
    }
    if value
        .chars()
        .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
    {
        return Err(ConfigError::validation(format!(
            "template value for {var:?} must be a single line: \
             it contains a line break or control character"
        )));
    }
    Ok(())
}

/// Each string token of `text`, a key or a value: its span, and its text as
/// TOML reads it. A comment is not a string token.
fn string_tokens(text: &str) -> Result<Vec<(Range<usize>, String)>> {
    // Parse first, so that a syntax error is TOML's error, with its line.
    let _: toml::Table = toml::from_str(text)?;
    let source = toml_parser::Source::new(text);
    let mut tokens = Vec::new();
    for token in source.lex() {
        if token.kind().encoding().is_none() {
            continue;
        }
        let Some(raw) = source.get(token) else {
            continue;
        };
        let (mut value, mut error) = (String::new(), None);
        let _ = raw.decode_scalar(&mut value, &mut error);
        if let Some(error) = error {
            return Err(ConfigError::validation(format!(
                "could not read the string {:?}: {error:?}",
                raw.as_str()
            )));
        }
        tokens.push((token.span().start()..token.span().end(), value));
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The output of `substitute`, parsed, so that a test asserts values and
    /// not layout.
    fn parsed(out: &str) -> toml::Table {
        toml::from_str(out).expect("substitute returns valid TOML")
    }

    #[test]
    fn distinct_variables_are_extracted_in_stable_order() {
        let document = r#"
actor = "${actorId}"
ns = "/support/${region}/${actorId}/*"
"#;
        let vars = variables(document).expect("valid");
        assert_eq!(
            vars.into_iter().collect::<Vec<_>>(),
            vec!["actorId".to_string(), "region".to_string()]
        );
    }

    #[test]
    fn an_untemplated_config_has_no_variables() {
        assert!(variables(r#"actor = "alice""#).expect("valid").is_empty());
    }

    #[test]
    fn a_placeholder_written_in_a_comment_is_not_a_variable() {
        let document = r#"
# hydrate ${ghost} once bound
actor = "alice" # another ${ghost}
"#;
        assert!(variables(document).expect("valid").is_empty());
    }

    #[test]
    fn a_malformed_placeholder_inside_a_comment_is_ignored() {
        let document = "# todo: ${bad name}\nactor = \"alice\"\n";
        assert!(variables(document).expect("valid").is_empty());
    }

    #[test]
    fn more_than_ten_distinct_variables_is_rejected_at_the_cap() {
        let document: String = (0..=MAX_TEMPLATED_VALUES)
            .map(|i| format!("k{i} = \"${{v{i}}}\"\n"))
            .collect();
        let error = variables(&document).expect_err("over cap");
        assert!(error.to_string().contains("maximum is 10"), "{error}");
    }

    #[test]
    fn exactly_ten_distinct_variables_is_allowed() {
        let document: String = (0..MAX_TEMPLATED_VALUES)
            .map(|i| format!("k{i} = \"${{v{i}}}\"\n"))
            .collect();
        assert_eq!(
            variables(&document).expect("at cap").len(),
            MAX_TEMPLATED_VALUES
        );
    }

    #[test]
    fn a_repeated_variable_counts_once_against_the_cap() {
        let document: String = (0..=MAX_TEMPLATED_VALUES)
            .map(|i| format!("k{i} = \"${{shared}}\"\n"))
            .collect();
        assert_eq!(
            variables(&document)
                .expect("one distinct var")
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["shared".to_string()]
        );
    }

    #[test]
    fn a_malformed_placeholder_is_rejected() {
        for bad in [
            r#"actor = "${bad name}""#,
            r#"actor = "${}""#,
            r#"actor = "${unterminated""#,
        ] {
            let error = variables(bad).expect_err("malformed");
            assert!(
                error.to_string().contains("malformed template placeholder"),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn substitution_fills_every_occurrence() {
        let document = "actor = \"${actorId}\"\nns = \"/t/${actorId}/${region}/*\"\n";
        let out = substitute(
            document,
            &bindings(&[("actorId", "alice"), ("region", "us-east-1")]),
        )
        .expect("all bound");
        let parsed = parsed(&out);
        assert_eq!(parsed["actor"].as_str(), Some("alice"));
        assert_eq!(parsed["ns"].as_str(), Some("/t/alice/us-east-1/*"));
    }

    #[test]
    fn substitution_errs_on_an_unbound_variable() {
        let error = substitute("a = \"${x}\"\nb = \"${y}\"\n", &bindings(&[("x", "1")]))
            .expect_err("unbound");
        assert!(
            error.to_string().contains("unbound template variables y"),
            "{error}"
        );
    }

    #[test]
    fn adjacent_placeholders_are_both_extracted_and_substituted() {
        let document = r#"path = "${a}${b}""#;
        assert_eq!(
            variables(document).unwrap().into_iter().collect::<Vec<_>>(),
            vec!["a".to_string(), "b".to_string()]
        );
        let out = substitute(document, &bindings(&[("a", "x"), ("b", "y")])).unwrap();
        assert_eq!(parsed(&out)["path"].as_str(), Some("xy"));
    }

    #[test]
    fn a_placeholder_at_end_of_input_is_handled() {
        let document = r#"actor = "${a}""#;
        assert_eq!(variables(document).unwrap().len(), 1);
        let out = substitute(document, &bindings(&[("a", "z")])).unwrap();
        assert_eq!(parsed(&out)["actor"].as_str(), Some("z"));
    }

    #[test]
    fn a_literal_dollar_without_a_brace_is_not_a_placeholder() {
        for document in [
            r#"price = "$5""#,
            r#"pattern = "a$b""#,
            r#"cmd = "echo $HOME""#,
        ] {
            assert!(variables(document).unwrap().is_empty(), "{document}");
        }
    }

    #[test]
    fn the_full_identifier_charset_is_accepted() {
        assert_eq!(
            variables(r#"v = "${A_b-1}""#)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["A_b-1".to_string()]
        );
    }

    #[test]
    fn a_nested_placeholder_is_rejected_as_malformed() {
        assert!(variables(r#"v = "${a${b}}""#).is_err());
        assert!(variables(r#"v = "${a${b}""#).is_err());
    }

    #[test]
    fn a_dollar_or_a_brace_next_to_a_placeholder_is_text() {
        for document in [r#"v = "$${x}""#, r#"v = "$${x}{""#, r#"v = "${x}}""#] {
            assert_eq!(
                variables(document).unwrap().into_iter().collect::<Vec<_>>(),
                vec!["x".to_string()],
                "{document}"
            );
        }
    }

    #[test]
    fn braces_without_a_dollar_are_ignored() {
        assert!(variables(r#"inline = '{ k = "v" }'"#).unwrap().is_empty());
    }

    #[test]
    fn safe_scalar_values_are_accepted() {
        for value in [
            "alice",
            "us-east-1",
            "team-memory",
            "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij",
            "path_segment.v2",
        ] {
            assert!(
                validate_value("v", value).is_ok(),
                "should accept {value:?}"
            );
        }
    }

    #[test]
    fn an_empty_value_is_refused() {
        let refused = validate_value("actorId", "").unwrap_err().to_string();
        assert!(refused.contains("empty"), "{refused}");
    }

    #[test]
    fn validate_value_rejects_only_line_breaks_and_control_chars() {
        for bad in [
            "a\nb",
            "a\rb",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\tb",
            "a\u{0}b",
        ] {
            assert!(validate_value("v", bad).is_err(), "should reject {bad:?}");
        }
        for ok in [
            "a = b",
            "[table]",
            "value # x",
            "arn:aws:bedrock-agentcore:us-east-1:1:memory/m-abcdefghij",
            "{not a map}",
        ] {
            assert!(validate_value("v", ok).is_ok(), "should accept {ok:?}");
        }
    }

    #[test]
    fn a_structure_looking_value_substitutes_as_a_plain_string() {
        let out = substitute(r#"actor = "${x}""#, &bindings(&[("x", r#"a = "b""#)])).unwrap();
        let parsed = parsed(&out);
        assert_eq!(parsed["actor"].as_str(), Some(r#"a = "b""#));
        assert!(parsed["actor"].is_str());
    }

    #[test]
    fn a_value_that_looks_like_a_key_splice_stays_a_string_not_structure() {
        // `validate_value` refuses this value at `bind`; `substitute` is safe without it.
        let document = r#"actor = "${actorId}""#;
        let splice = "alice\"\nmount_point = \"/etc";
        let out = substitute(document, &bindings(&[("actorId", splice)]))
            .expect("substitution never injects structure");
        let parsed = parsed(&out);
        assert!(parsed.get("mount_point").is_none());
        assert_eq!(parsed["actor"].as_str(), Some(splice));
    }

    #[test]
    fn a_whole_value_placeholder_binds_as_a_string_never_a_coerced_type() {
        for value in [
            "123456789012",
            "true",
            "no",
            "null",
            "~",
            "0755",
            "0x1F",
            "0o755",
            "inf",
            "nan",
            "1979-05-27",
            "yes",
            "off",
        ] {
            let out = substitute(r#"actor = "${a}""#, &bindings(&[("a", value)])).unwrap();
            assert_eq!(
                parsed(&out)["actor"].as_str(),
                Some(value),
                "value {value:?}"
            );
        }
    }

    #[test]
    fn an_array_value_also_binds_as_a_string() {
        let out = substitute(r#"tags = ["${x}"]"#, &bindings(&[("x", "123456789012")])).unwrap();
        assert_eq!(parsed(&out)["tags"][0].as_str(), Some("123456789012"));
    }

    #[test]
    fn substitution_keeps_each_line_of_the_file_so_an_error_names_its_line() {
        let document = "version = 1\n# The mount.\nmount_point = \"/tmp/x\"  # here\n\n\
                        [sources.\"${kind}\".team]\nwrite.trajectory.actor = '${actor}'\n";
        let out = substitute(
            document,
            &bindings(&[("kind", "notes"), ("actor", "alice \"a\"")]),
        )
        .unwrap();
        assert_eq!(
            out,
            "version = 1\n# The mount.\nmount_point = \"/tmp/x\"  # here\n\n\
             [sources.\"notes\".team]\nwrite.trajectory.actor = 'alice \"a\"'\n"
        );
    }

    #[test]
    fn a_bare_unquoted_placeholder_is_rejected_cleanly() {
        // A placeholder must be in a quoted string: a bare `${x}` is not a TOML value.
        let error = substitute("[deep]\na = ${x}\n", &bindings(&[("x", "1")])).unwrap_err();
        assert!(matches!(error, ConfigError::Toml(_)), "{error}");
        assert!(error.to_string().contains("line 2"), "{error}");
    }

    #[test]
    fn the_same_variable_in_a_key_and_a_value_substitutes_both() {
        let out = substitute(r#""prefix${a}" = "${a}""#, &bindings(&[("a", "X")])).unwrap();
        assert_eq!(parsed(&out)["prefixX"].as_str(), Some("X"));
    }

    #[test]
    fn a_list_item_placeholder_binds_as_a_string() {
        let out = substitute(r#"ns = ["${a}"]"#, &bindings(&[("a", "123")])).unwrap();
        assert_eq!(parsed(&out)["ns"][0].as_str(), Some("123"));
    }

    #[test]
    fn an_embedded_numeric_placeholder_stays_plain_and_parses_as_a_string() {
        let out = substitute(
            r#"ns = "/actor/${a}/*""#,
            &bindings(&[("a", "123456789012")]),
        )
        .unwrap();
        assert_eq!(parsed(&out)["ns"].as_str(), Some("/actor/123456789012/*"));
    }

    #[test]
    fn each_string_form_is_read_as_toml_reads_it() {
        let document = r#"a = "\u0024{x}"
b = '${y}'
c = """
${z}"""
d = '''
${w}'''
"#;
        assert_eq!(
            variables(document).unwrap().into_iter().collect::<Vec<_>>(),
            ["w", "x", "y", "z"]
        );
        let values = bindings(&[("x", "1"), ("y", "2"), ("z", "3"), ("w", "4")]);
        let out = parsed(&substitute(document, &values).unwrap());
        for (key, value) in [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")] {
            assert_eq!(out[key].as_str(), Some(value), "{key}");
        }
    }

    #[test]
    fn a_quote_inside_a_value_round_trips() {
        for value in ["o'brien", r#"say "hi""#, r"back\slash"] {
            let out = substitute(r#"actor = "${a}""#, &bindings(&[("a", value)])).unwrap();
            assert_eq!(parsed(&out)["actor"].as_str(), Some(value), "{value:?}");
        }
    }

    #[test]
    fn unicode_line_and_paragraph_separators_are_rejected() {
        // U+2028 and U+2029 are line breaks, but `char::is_control` is false for them.
        for value in ["x\u{2028}- evil", "a\u{2029}b"] {
            assert!(validate_value("region", value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn substitution_keeps_the_sources_in_the_order_of_the_file() {
        let document = r#"
version = 1
mount_point = "/mnt/context"

[sources.zeta]
kind = "agentcore-memory"
actor = "${actor}"

[sources.alpha]
kind = "agentcore-memory"
actor = "bob"
"#;
        let out = substitute(document, &bindings(&[("actor", "alice")])).unwrap();
        let zeta = out.find("zeta").unwrap();
        let alpha = out.find("alpha").unwrap();
        assert!(zeta < alpha, "{out}");
    }

    #[test]
    fn substituted_output_keeps_nested_tables_and_arrays_of_tables() {
        let document = r#"
version = 1
mount_point = "/mnt/context"

refresh_interval_seconds = 60

[sources.notes]
kind = "agentcore-memory"
namespaces = ["/actor/${actorId}/*"]

[[sources.notes.prefetch]]
from = "/actor/${actorId}/*"
"#;
        let out = substitute(document, &bindings(&[("actorId", "alice")])).unwrap();
        let mut expected = crate::parse::parse_document(document).unwrap();
        let notes = &mut expected["sources"]["notes"];
        notes["namespaces"][0] = "/actor/alice/*".into();
        notes["prefetch"][0]["from"] = "/actor/alice/*".into();
        assert_eq!(crate::parse::parse_document(&out).unwrap(), expected);
    }
}
