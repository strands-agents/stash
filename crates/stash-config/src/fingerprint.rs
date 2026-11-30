use serde_json::{Number, Value};
use sha2::{Digest, Sha256};

use crate::{Result, parse::parse_document};

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Stable identity for one named mount's unresolved configuration template.
///
/// Parsing first deliberately ignores TOML formatting, comments, and table-key
/// order. Template strings remain unresolved and therefore remain
/// part of the identity. Bindings are stored separately and are never hashed.
pub fn configuration_fingerprint(name: &str, text: &str) -> Result<String> {
    Ok(fingerprint_of(name, &parse_document(text)?))
}

fn fingerprint_of(name: &str, parsed: &Value) -> String {
    let canonical = canonical_json(parsed);
    let mut hash = Sha256::new();
    hash.update(b"stash-mount-configuration-v1\0");
    hash.update((name.len() as u64).to_be_bytes());
    hash.update(name.as_bytes());
    hash.update((canonical.len() as u64).to_be_bytes());
    hash.update(canonical.as_bytes());
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => canonical_number(value),
        // `Display` for a `Value` writes the same escaped JSON that
        // `serde_json::to_string` would, and cannot fail.
        Value::String(_) => value.to_string(),
        Value::Array(values) => {
            let body = values
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{body}]")
        }
        Value::Object(values) => {
            let mut properties = values.iter().collect::<Vec<_>>();
            properties.sort_unstable_by_key(|(key, _)| *key);
            let body = properties
                .iter()
                .map(|(key, value)| {
                    let encoded = Value::String((*key).clone()).to_string();
                    format!("{encoded}:{}", canonical_json(value))
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
    }
}

/// Normalize numeric spellings only inside the unambiguous safe-integer range.
///
/// TOML integers retain their integer representation. Float spellings are
/// folded into that representation only where every neighboring integer also
/// has a distinct `f64` representation,
/// making `1000`, `1000.0`, and `1e3` equivalent without conflating
/// large integers that round to the same `f64`. At and beyond `2^53`, integer
/// and float spellings deliberately remain distinct because the parsed float
/// no longer identifies which integer token produced it.
fn canonical_number(value: &Number) -> String {
    if let Some(integer) = value.as_i64() {
        return format!("i:{integer}");
    }
    if let Some(integer) = value.as_u64() {
        return format!("u:{integer}");
    }

    // A `Number` is an i64, a u64 or an f64, and the first two returned above,
    // so this is the f64 case; its own JSON text is the fallback.
    let Some(float) = value.as_f64() else {
        return value.to_string();
    };
    if float == 0.0 {
        return "i:0".to_string();
    }
    if float.fract() == 0.0 && float.abs() <= MAX_SAFE_INTEGER {
        return format!("i:{}", float as i64);
    }
    format!("f:{value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config whose only difference between calls is how `cache_max_bytes` is
    /// spelled.
    fn with_max_size(spelling: &str) -> String {
        format!("version = 1\nmount_point = \"/mnt/context\"\ncache_max_bytes = {spelling}\n")
    }

    fn with_actor(mount_point: &str, actor: &str) -> String {
        format!(
            r#"version = 1
mount_point = "{mount_point}"

[sources.team]
kind = "agentcore-memory"
actor = "{actor}"
"#
        )
    }

    #[test]
    fn equivalent_toml_has_one_fingerprint() {
        let compact = r#"version = 1
mount_point = "/mnt/context"
sources = { team = { kind = "agentcore-memory", arn = "a", actor = "${actorId}" } }"#;
        let formatted = r#"
        # Comments, whitespace, table style, and key order are not configuration
        # identity.
        version = 1
        sources.team = { actor = "${actorId}", arn = "a", kind = "agentcore-memory" }
        mount_point = "/mnt/context" # the directory to mount
        "#;
        let dotted = r#"
        mount_point = "/mnt/context"
        version = 0x1

        [sources.team]
        kind = "agentcore-memory"
        actor = '${actorId}'
        arn = "a"
        "#;
        let expected = configuration_fingerprint("memory", compact).unwrap();
        assert_eq!(
            configuration_fingerprint("memory", formatted).unwrap(),
            expected
        );
        assert_eq!(
            configuration_fingerprint("memory", dotted).unwrap(),
            expected
        );
    }

    #[test]
    fn unresolved_template_and_mount_identity_are_hashed() {
        let actor = with_actor("/mnt/context", "${actorId}");
        let user = with_actor("/mnt/context", "${userId}");
        let other_path = with_actor("/mnt/other", "${actorId}");
        assert_ne!(
            configuration_fingerprint("memory", &actor).unwrap(),
            configuration_fingerprint("memory", &user).unwrap()
        );
        assert_ne!(
            configuration_fingerprint("memory", &actor).unwrap(),
            configuration_fingerprint("memory", &other_path).unwrap()
        );
        assert_ne!(
            configuration_fingerprint("memory", &actor).unwrap(),
            configuration_fingerprint("other", &actor).unwrap()
        );
    }

    #[test]
    fn equivalent_numeric_spellings_have_one_fingerprint() {
        // TOML integer spellings (underscores, hex, octal, binary, a plus sign)
        // and float spellings of the same whole number are one value.
        let expected = configuration_fingerprint("memory", &with_max_size("1000")).unwrap();
        for spelling in [
            "1_000",
            "+1000",
            "0x3E8",
            "0o1750",
            "0b1111101000",
            "1000.0",
            "1e3",
            "1E3",
            "1e+3",
            "10_0e1",
        ] {
            assert_eq!(
                configuration_fingerprint("memory", &with_max_size(spelling)).unwrap(),
                expected,
                "{spelling}"
            );
        }
    }

    #[test]
    fn distinct_large_numbers_do_not_collide_through_f64_rounding() {
        let lower = with_max_size("9007199254740992");
        let higher = with_max_size("9007199254740993.0");
        assert_ne!(
            configuration_fingerprint("memory", &lower).unwrap(),
            configuration_fingerprint("memory", &higher).unwrap()
        );
    }

    #[test]
    fn integer_and_float_at_the_unsafe_boundary_remain_distinct() {
        let integer = with_max_size("9007199254740992");
        let float = with_max_size("9007199254740992.0");
        assert_ne!(
            configuration_fingerprint("memory", &integer).unwrap(),
            configuration_fingerprint("memory", &float).unwrap()
        );
    }

    #[test]
    fn signed_zero_has_one_fingerprint() {
        let expected = configuration_fingerprint("memory", &with_max_size("0")).unwrap();
        for spelling in ["-0", "+0", "0.0", "-0.0", "+0.0"] {
            assert_eq!(
                configuration_fingerprint("memory", &with_max_size(spelling)).unwrap(),
                expected,
                "{spelling}"
            );
        }
    }

    #[test]
    fn a_non_finite_number_has_no_fingerprint() {
        // TOML can spell `inf` and `nan`, but they have no canonical form, so
        // the document is rejected rather than given an identity.
        for spelling in ["inf", "+inf", "-inf", "nan", "+nan", "-nan"] {
            let error = configuration_fingerprint("memory", &with_max_size(spelling))
                .expect_err("non-finite number");
            assert!(
                error.to_string().contains("a number must be finite"),
                "{spelling}: {error}"
            );
        }
    }
}
