//! Reading a kind's JSON schema: which keys a source table can hold, and the
//! questions that a form asks about them.

use serde_json::Value;

struct Walk<'a> {
    root: &'a Value,
}

impl<'a> Walk<'a> {
    /// `node`, with a `$ref` followed into the root's `$defs`.
    fn resolve(&self, node: &'a Value) -> &'a Value {
        let target = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix("#/$defs/"))
            .and_then(|name| self.root.get("$defs")?.get(name));
        match target {
            Some(target) => self.resolve(target),
            None => node,
        }
    }

    /// `node`, or each schema that it allows in `anyOf`, `oneOf`, and `allOf`.
    fn variants(&self, node: &'a Value) -> Vec<&'a Value> {
        let node = self.resolve(node);
        let mut found = vec![node];
        for key in ["anyOf", "oneOf", "allOf"] {
            for part in node
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                found.extend(self.variants(part));
            }
        }
        found
    }
}

/// One key that a form asks about, read from a kind's schema.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub key: String,
    /// The schema's `title`, or else the key.
    pub title: String,
    /// The schema's `description`: the doc comment of the field.
    pub help: String,
    pub shape: Shape,
    pub required: bool,
    /// `x-advanced`: asked behind the source's "customize" gate.
    pub advanced: bool,
}

/// What a field holds, and so how a form asks for it.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Text,
    Number,
    Flag,
    /// One of `options`. `hints` holds what an option means, by option, for
    /// each one that the schema describes.
    Choice {
        options: Vec<String>,
        hints: Vec<(String, String)>,
    },
    /// A list of strings.
    Texts,
    /// A list of tables, each of these fields.
    Entries(Vec<Field>),
    /// A table of these fields.
    Table(Vec<Field>),
    /// A table that turns something on by being there, as
    /// `write.trajectory = {}`: a form asks yes or no, then its fields.
    Switch(Vec<Field>),
    /// A table with one key, the variant, which holds that variant's fields:
    /// `auth = { bearer = { ... } }`. `default` is the variant in effect when
    /// the key is absent. `suggested` (`x-suggested`) is the variant that a
    /// form selects first, when it differs from `default`.
    Variants {
        variants: Vec<Variant>,
        default: Option<String>,
        suggested: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Variant {
    pub name: String,
    pub help: String,
    pub fields: Vec<Field>,
}

/// The fields of the table that `schema` describes, in the order of its
/// properties. A source's own form asks for the keys that every source has, so
/// they are not among the fields of its kind.
pub fn fields(schema: &Value) -> Vec<Field> {
    let walk = Walk { root: schema };
    walk.fields(schema)
        .into_iter()
        .filter(|field| !crate::COMMON_KEYS.contains(&field.key.as_str()))
        .collect()
}

impl<'a> Walk<'a> {
    fn fields(&self, node: &'a Value) -> Vec<Field> {
        let variants = self.variants(node);
        let required: Vec<&str> = variants
            .iter()
            .filter_map(|variant| variant.get("required").and_then(Value::as_array))
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        variants
            .iter()
            .filter_map(|variant| variant.get("properties").and_then(Value::as_object))
            .flatten()
            .map(|(key, schema)| {
                let flag = |name: &str| schema.get(name).and_then(Value::as_bool).unwrap_or(false);
                let text = |name: &str| {
                    schema
                        .get(name)
                        .or_else(|| self.resolve(schema).get(name))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                };
                Field {
                    key: key.clone(),
                    title: text("title").unwrap_or_else(|| key.clone()),
                    help: text("description").unwrap_or_default(),
                    shape: self.shape(schema),
                    required: required.contains(&key.as_str()),
                    advanced: flag("x-advanced"),
                }
            })
            .collect()
    }

    fn shape(&self, schema: &'a Value) -> Shape {
        let options = self.variants(schema);
        let non_null: Vec<&Value> = options
            .iter()
            .copied()
            .filter(|option| option.get("type").and_then(Value::as_str) != Some("null"))
            .collect();
        let nullable = non_null.len() < options.len();
        let is = |kind: &str| {
            non_null.iter().any(|option| match option.get("type") {
                Some(Value::String(found)) => found == kind,
                Some(Value::Array(found)) => found.iter().any(|t| t.as_str() == Some(kind)),
                _ => false,
            })
        };
        let mut options = Vec::new();
        let mut hints = Vec::new();
        for option in &non_null {
            if let Some(values) = option.get("enum").and_then(Value::as_array) {
                options.extend(values.iter().filter_map(Value::as_str).map(str::to_string));
            } else if let Some(one) = option.get("const").and_then(Value::as_str) {
                options.push(one.to_string());
                if let Some(hint) = option.get("description").and_then(Value::as_str) {
                    hints.push((one.to_string(), hint.to_string()));
                }
            }
        }
        if !options.is_empty() {
            return Shape::Choice { options, hints };
        }
        let tagged: Vec<Variant> = non_null
            .iter()
            .filter_map(|option| {
                let properties = option.get("properties")?.as_object()?;
                let required = option.get("required")?.as_array()?;
                let [Value::String(name)] = required.as_slice() else {
                    return None;
                };
                (properties.len() == 1).then(|| Variant {
                    name: name.clone(),
                    help: option
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    fields: properties
                        .get(name)
                        .map(|inner| self.fields(inner))
                        .unwrap_or_default(),
                })
            })
            .collect();
        if tagged.len() > 1 {
            let default = schema
                .get("default")
                .and_then(Value::as_object)
                .and_then(|table| table.keys().next().cloned());
            let suggested = schema
                .get("x-suggested")
                .and_then(Value::as_str)
                .map(str::to_string);
            return Shape::Variants {
                variants: tagged,
                default,
                suggested,
            };
        }
        if is("array") {
            let item = non_null.iter().find_map(|option| option.get("items"));
            return match item.map(|item| self.fields(item)) {
                Some(fields) if !fields.is_empty() => Shape::Entries(fields),
                _ => Shape::Texts,
            };
        }
        if is("integer") || is("number") {
            return Shape::Number;
        }
        if is("boolean") {
            return Shape::Flag;
        }
        if is("object") {
            let fields = self.fields(schema);
            return if nullable {
                Shape::Switch(fields)
            } else {
                Shape::Table(fields)
            };
        }
        Shape::Text
    }
}

/// The candidate that is fewest edits from `key`, if it is near enough to be
/// a typo of it.
pub(crate) fn closest<'a>(
    key: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let most = (key.chars().count() / 3).max(1);
    candidates
        .into_iter()
        .map(|candidate| (edits(key, candidate), candidate))
        .filter(|(distance, _)| *distance <= most)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate.to_string())
}

/// The edits from `a` to `b`, in characters: inserts, deletes, substitutions,
/// and swaps of two neighbours, so `form` is one edit from `from`.
fn edits(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    // `rows[i][j]` is the edits from the first `i` of `a` to the first `j` of `b`.
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        if let Some(first) = row.first_mut() {
            *first = i;
        }
    }
    if let Some(top) = rows.first_mut() {
        for (j, cell) in top.iter_mut().enumerate() {
            *cell = j;
        }
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let at = |i: usize, j: usize| rows.get(i).and_then(|row| row.get(j)).copied();
            let (left, right) = (a.get(i - 1), b.get(j - 1));
            let cost = usize::from(left != right);
            let mut best = (at(i - 1, j).unwrap_or(usize::MAX) + 1)
                .min(at(i, j - 1).unwrap_or(usize::MAX) + 1)
                .min(at(i - 1, j - 1).unwrap_or(usize::MAX) + cost);
            if i > 1 && j > 1 && left == b.get(j - 2) && a.get(i - 2) == right {
                best = best.min(at(i - 2, j - 2).unwrap_or(usize::MAX) + 1);
            }
            if let Some(cell) = rows.get_mut(i).and_then(|row| row.get_mut(j)) {
                *cell = best;
            }
        }
    }
    rows.last()
        .and_then(|row| row.last())
        .copied()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Deserialize, JsonSchema, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Access {
        Direct { profile: Option<String> },
        Gateway { gateway_url: String },
    }

    #[derive(Deserialize, JsonSchema)]
    #[expect(dead_code, reason = "a schema for the test, which reads no field")]
    struct Selector {
        from: String,
    }

    #[test]
    fn the_bearer_form_asks_for_a_token_variable_or_a_token_file_and_needs_neither() {
        #[derive(Deserialize, JsonSchema)]
        #[expect(dead_code, reason = "a schema for the test, which reads no field")]
        struct Form {
            auth: stash_backend::EndpointAuth,
        }

        let schema = schemars::schema_for!(Form).to_value();
        let [auth] = fields(&schema).try_into().unwrap();
        let Shape::Variants { variants, .. } = auth.shape else {
            panic!("auth is a choice of variants: {:?}", auth.shape);
        };
        let bearer = variants
            .iter()
            .find(|variant| variant.name == "bearer")
            .unwrap();
        let asked: Vec<(&str, &Shape, bool)> = bearer
            .fields
            .iter()
            .map(|field| (field.key.as_str(), &field.shape, field.required))
            .collect();
        assert_eq!(
            asked,
            [("env", &Shape::Text, false), ("file", &Shape::Text, false)]
        );
    }

    #[test]
    fn each_field_has_its_shape_its_words_and_whether_it_is_required() {
        #[derive(Deserialize, JsonSchema)]
        #[expect(dead_code, reason = "a schema for the test, which reads no field")]
        struct Form {
            /// The memory to read.
            #[schemars(title = "Memory ARN")]
            arn: String,
            #[serde(default)]
            #[schemars(extend("x-advanced" = true))]
            limit: Option<std::num::NonZeroUsize>,
            #[serde(default)]
            #[schemars(extend("x-write" = true))]
            write: Option<Write>,
            /// What every source has, which the form of its source asks.
            #[serde(default)]
            description: String,
            #[serde(default)]
            names: Vec<String>,
            #[serde(default)]
            prefetch: Vec<Selector>,
            #[serde(default = "direct")]
            access: Access,
            op: Op,
        }

        #[derive(Deserialize, JsonSchema, serde::Serialize)]
        #[serde(rename_all = "lowercase")]
        enum Op {
            /// After it.
            Gt,
            /// Before it.
            Lt,
        }

        #[derive(Deserialize, JsonSchema)]
        #[expect(dead_code, reason = "a schema for the test, which reads no field")]
        struct Write {
            actor: String,
        }

        fn direct() -> Access {
            Access::Direct { profile: None }
        }

        let schema = schemars::schema_for!(Form).to_value();
        let shapes: Vec<(String, Shape, bool)> = fields(&schema)
            .into_iter()
            .map(|field| (field.key, field.shape, field.required))
            .collect();
        let access = Shape::Variants {
            variants: vec![
                Variant {
                    name: "direct".into(),
                    help: String::new(),
                    fields: fields(&schemars::schema_for!(DirectKeys).to_value()),
                },
                Variant {
                    name: "gateway".into(),
                    help: String::new(),
                    fields: fields(&schemars::schema_for!(GatewayKeys).to_value()),
                },
            ],
            default: Some("direct".into()),
            suggested: None,
        };
        assert_eq!(
            shapes,
            [
                ("access".into(), access, false),
                ("arn".into(), Shape::Text, true),
                ("limit".into(), Shape::Number, false),
                ("names".into(), Shape::Texts, false),
                (
                    "op".into(),
                    Shape::Choice {
                        options: vec!["gt".into(), "lt".into()],
                        hints: vec![
                            ("gt".into(), "After it.".into()),
                            ("lt".into(), "Before it.".into())
                        ]
                    },
                    true
                ),
                (
                    "prefetch".into(),
                    Shape::Entries(fields(&schemars::schema_for!(Selector).to_value())),
                    false
                ),
                (
                    "write".into(),
                    Shape::Switch(fields(&schemars::schema_for!(Write).to_value())),
                    false
                ),
            ]
        );
        let arn = fields(&schema)
            .into_iter()
            .find(|f| f.key == "arn")
            .unwrap();
        assert_eq!(
            (arn.title.as_str(), arn.help.as_str()),
            ("Memory ARN", "The memory to read.")
        );
        let by_key = |key: &str| fields(&schema).into_iter().find(|f| f.key == key).unwrap();
        assert!(by_key("limit").advanced);
        assert!(!by_key("arn").advanced);
    }

    #[derive(Deserialize, JsonSchema)]
    #[expect(dead_code, reason = "a schema for the test, which reads no field")]
    struct DirectKeys {
        profile: Option<String>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[expect(dead_code, reason = "a schema for the test, which reads no field")]
    struct GatewayKeys {
        gateway_url: String,
    }
}
