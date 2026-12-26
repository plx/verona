//! Partial-JSON accumulator for streamed tool arguments. Owned by #52.
//!
//! Providers stream a tool call's arguments as fragments of one JSON text.
//! [`PartialJson`] collects the fragments. At any point,
//! [`snapshot`](PartialJson::snapshot) gives a best-effort value for what has
//! arrived so far, and at the end [`finish`](PartialJson::finish) parses the
//! whole text strictly.
//!
//! The best-effort value is built with jiter's partial mode and follows these
//! rules:
//!
//! - Open objects, arrays and strings are closed where the text stops.
//! - A string cut inside an escape keeps the characters before the escape. A
//!   `\u` escape for the first half of a surrogate pair waits for the second.
//! - A number is kept once what has arrived is a valid number, so `12` reads
//!   as 12 even if `3` follows. A number that ends in `-`, `.`, `e`, `E` or `+`
//!   is left out until more digits arrive.
//! - `true`, `false` and `null` are left out until they are complete.
//! - An object member is left out until its key is complete and its value
//!   can be read by the rules above.
//!
//! The snapshot is a preview, not a promise. Invalid input can still give a
//! value, because jiter's partial mode stops reading at the first point it
//! cannot continue. Only [`finish`](PartialJson::finish) decides whether the
//! arguments are valid.
//!
//! ```
//! use serde_json::json;
//! use verona_provider::partial_json::PartialJson;
//!
//! let mut args = PartialJson::new();
//! args.push(r#"{"path": "src/ma"#);
//! assert_eq!(args.snapshot(), Some(json!({"path": "src/ma"})));
//! args.push(r#"in.rs", "line": 4"#);
//! assert_eq!(args.snapshot(), Some(json!({"path": "src/main.rs", "line": 4})));
//! args.push("2}");
//! assert_eq!(args.finish().unwrap(), json!({"path": "src/main.rs", "line": 42}));
//! ```

use jiter::{JsonValue, PartialMode};
use serde_json::{Map, Number, Value};

/// Why the accumulated text is not a complete JSON document.
#[derive(Debug, thiserror::Error)]
pub enum PartialJsonError {
    /// No text arrived, or only whitespace. Some providers stream nothing for
    /// a tool call without arguments, so callers may want to treat this as an
    /// empty object.
    #[error("no JSON text was received")]
    Empty,
    /// The text is not valid JSON, or it stops before the document ends.
    #[error("invalid JSON")]
    Invalid(#[from] serde_json::Error),
}

/// Accumulates fragments of one JSON text, such as a tool call's streamed
/// arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartialJson {
    text: String,
}

impl PartialJson {
    /// Creates an empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends the next fragment.
    pub fn push(&mut self, fragment: &str) {
        self.text.push_str(fragment);
    }

    /// The text received so far.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether no text has been received.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Takes the text received so far.
    #[must_use]
    pub fn into_string(self) -> String {
        self.text
    }

    /// A best-effort value for the text so far, by the rules in the
    /// [module documentation](self).
    ///
    /// Returns `None` when nothing can be read yet, such as for empty text or
    /// a lone `-`, and when the text so far is invalid at its start. Each call
    /// parses the whole text again, so a caller previewing a large argument
    /// may want to throttle calls.
    #[must_use]
    pub fn snapshot(&self) -> Option<Value> {
        let value =
            JsonValue::parse_with_config(self.text.as_bytes(), false, PartialMode::TrailingStrings)
                .ok()?;
        to_serde(&value)
    }

    /// Parses the whole text strictly, as one complete JSON document.
    ///
    /// This does not consume the accumulator, so the raw text stays available
    /// to report alongside an error.
    ///
    /// # Errors
    ///
    /// Returns [`PartialJsonError::Empty`] if the text is empty or only
    /// whitespace, and [`PartialJsonError::Invalid`] if it is not one valid
    /// JSON document.
    pub fn finish(&self) -> Result<Value, PartialJsonError> {
        if self
            .text
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return Err(PartialJsonError::Empty);
        }
        Ok(serde_json::from_str(&self.text)?)
    }
}

/// Converts a jiter value to a `serde_json` value. Numbers convert the way
/// `serde_json` would parse them: integers that fit in `i64` or `u64` stay
/// exact, and larger ones become floats. Returns `None` for a number no `f64`
/// can hold.
fn to_serde(value: &JsonValue<'_>) -> Option<Value> {
    Some(match value {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(b) => Value::Bool(*b),
        JsonValue::Int(int) => Value::from(*int),
        JsonValue::BigInt(big) => match u64::try_from(big) {
            Ok(int) => Value::from(int),
            Err(_) => Value::Number(Number::from_f64(big.to_string().parse().ok()?)?),
        },
        JsonValue::Float(float) => Value::Number(Number::from_f64(*float)?),
        JsonValue::Str(s) => Value::String(s.to_string()),
        JsonValue::Array(items) => Value::Array(items.iter().map(to_serde).collect::<Option<_>>()?),
        JsonValue::Object(members) => Value::Object(
            members
                .iter()
                .map(|(key, value)| Some((key.to_string(), to_serde(value)?)))
                .collect::<Option<Map<_, _>>>()?,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use proptest::prelude::*;
    use serde_json::json;

    fn snapshot(text: &str) -> Option<Value> {
        let mut acc = PartialJson::new();
        acc.push(text);
        acc.snapshot()
    }

    #[test]
    fn strings_cut_mid_escape() {
        let cases = [
            (r#"{"s": "ab\"#, json!({"s": "ab"})),
            (r#"{"s": "ab\n"#, json!({"s": "ab\n"})),
            (r#"{"s": "ab\""#, json!({"s": "ab\""})),
            (r#"{"s": "ab\u"#, json!({"s": "ab"})),
            (r#"{"s": "ab\u00"#, json!({"s": "ab"})),
            (r#"{"s": "ab\u00e"#, json!({"s": "ab"})),
            (r#"{"s": "abé"#, json!({"s": "ab\u{e9}"})),
            (r#"{"s": "ab\ud83d"#, json!({"s": "ab"})),
            (r#"{"s": "ab\ud83d\"#, json!({"s": "ab"})),
            (r#"{"s": "ab\ud83d\ude"#, json!({"s": "ab"})),
            (r#"{"s": "ab😀"#, json!({"s": "ab\u{1F600}"})),
            (r#"["a\\", "b\"#, json!(["a\\", "b"])),
            (r#""\"#, json!("")),
            (r#""tab\t"#, json!("tab\t")),
        ];
        for (text, expected) in cases {
            assert_eq!(snapshot(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn numbers_cut_mid_token() {
        let cases = [
            (r#"{"n": -"#, json!({})),
            (r#"{"n": 1"#, json!({"n": 1})),
            (r#"{"n": 12"#, json!({"n": 12})),
            (r#"{"n": -12"#, json!({"n": -12})),
            (r#"{"n": 1."#, json!({})),
            (r#"{"n": 1.5"#, json!({"n": 1.5})),
            (r#"{"n": 1.5e"#, json!({})),
            (r#"{"n": 1.5e-"#, json!({})),
            (r#"{"n": 1.5e+"#, json!({})),
            (r#"{"n": 1.5e-3"#, json!({"n": 0.0015})),
            (r#"{"a": "x", "n": 2."#, json!({"a": "x"})),
            ("[1, 2, -", json!([1, 2])),
            ("[1, 2.5E", json!([1])),
            ("18446744073709551615", json!(u64::MAX)),
            ("-9223372036854775808", json!(i64::MIN)),
        ];
        for (text, expected) in cases {
            assert_eq!(snapshot(text), Some(expected), "{text}");
        }
        let big = "123456789012345678901234567890";
        let expected = json!(big.parse::<f64>().unwrap());
        assert_eq!(snapshot(big), Some(expected.clone()));
        let mut acc = PartialJson::new();
        acc.push(big);
        assert_eq!(acc.finish().unwrap(), expected);
        assert_eq!(snapshot("-"), None);
        assert_eq!(snapshot("1."), None);
        assert_eq!(snapshot("1e"), None);
    }

    #[test]
    fn keys_literals_and_containers() {
        let cases = [
            ("{", json!({})),
            (r#"{""#, json!({})),
            (r#"{"pa"#, json!({})),
            (r#"{"path""#, json!({})),
            (r#"{"path":"#, json!({})),
            (r#"{"path": "#, json!({})),
            (r#"{"path": ""#, json!({"path": ""})),
            (r#"{"ok": tr"#, json!({})),
            (r#"{"ok": true"#, json!({"ok": true})),
            (r#"{"v": nul"#, json!({})),
            (r#"{"v": null, "w": fa"#, json!({"v": null})),
            (
                r#"{"a": [1, {"b": [true, "c"#,
                json!({"a": [1, {"b": [true, "c"]}]}),
            ),
            (r#"{"a": 1,"#, json!({"a": 1})),
            (r#"{"a": 1, "#, json!({"a": 1})),
            ("[[[", json!([[[]]])),
            (r#"{"a": 1}"#, json!({"a": 1})),
        ];
        for (text, expected) in cases {
            assert_eq!(snapshot(text), Some(expected), "{text}");
        }
        assert_eq!(snapshot(""), None);
        assert_eq!(snapshot("  \n"), None);
        assert_eq!(snapshot("x"), None);
    }

    #[test]
    fn finish_is_strict() {
        let mut acc = PartialJson::new();
        assert!(matches!(acc.finish(), Err(PartialJsonError::Empty)));
        acc.push(" \n\t");
        assert!(matches!(acc.finish(), Err(PartialJsonError::Empty)));

        for text in [
            r#"{"a": 1"#,
            r#"{"a": 1} x"#,
            r#"{"a": 1,}"#,
            r#"{"s": "ab\ud83d"}"#,
            "[1 2",
            "tr",
        ] {
            let mut acc = PartialJson::new();
            acc.push(text);
            assert!(
                matches!(acc.finish(), Err(PartialJsonError::Invalid(_))),
                "{text}"
            );
        }

        let mut acc = PartialJson::new();
        for fragment in ["{\"cmd\": \"ls", " -la\", \"timeout\"", ": 30}"] {
            acc.push(fragment);
        }
        assert_eq!(
            acc.finish().unwrap(),
            json!({"cmd": "ls -la", "timeout": 30})
        );
        assert_eq!(acc.as_str(), r#"{"cmd": "ls -la", "timeout": 30}"#);
    }

    /// Whether `partial` could be a snapshot of a prefix of `full`: objects
    /// hold a subset of the members, arrays a prefix of the elements, strings
    /// a prefix of the text, and numbers any number.
    fn compatible(partial: &Value, full: &Value) -> bool {
        match (partial, full) {
            (Value::Object(partial), Value::Object(full)) => partial
                .iter()
                .all(|(key, value)| full.get(key).is_some_and(|full| compatible(value, full))),
            (Value::Array(partial), Value::Array(full)) => {
                partial.len() <= full.len()
                    && partial.iter().zip(full).all(|(p, f)| compatible(p, f))
            }
            (Value::String(partial), Value::String(full)) => full.starts_with(partial.as_str()),
            (Value::Number(_), Value::Number(_)) => true,
            _ => partial == full,
        }
    }

    /// JSON values whose numbers survive a text round trip exactly.
    fn json_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::from),
            any::<u64>().prop_map(Value::from),
            (-4096i32..4096).prop_map(|n| json!(f64::from(n) / 64.0)),
            any::<String>().prop_map(Value::String),
            "[\"\\\\a-z\u{e9}\u{1F600}]{0,8}".prop_map(Value::String),
        ];
        leaf.prop_recursive(4, 48, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
                prop::collection::btree_map("[a-z\"\\\\]{0,6}", inner, 0..6)
                    .prop_map(|members| Value::Object(members.into_iter().collect())),
            ]
        })
    }

    /// Fragments of `text`, cut at char boundaries near the given offsets.
    fn fragments<'a>(text: &'a str, indexes: &[prop::sample::Index]) -> Vec<&'a str> {
        let mut cuts: Vec<usize> = indexes
            .iter()
            .map(|index| {
                let mut cut = index.index(text.len() + 1);
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                cut
            })
            .collect();
        cuts.sort_unstable();
        let mut out = Vec::new();
        let mut start = 0;
        for cut in cuts {
            out.push(&text[start..cut]);
            start = cut;
        }
        out.push(&text[start..]);
        out
    }

    proptest! {
        #[test]
        fn any_fragmenting_of_a_valid_document_parses_back(
            value in json_value(),
            pretty in any::<bool>(),
            indexes in prop::collection::vec(any::<prop::sample::Index>(), 0..12),
        ) {
            let text = if pretty {
                serde_json::to_string_pretty(&value).unwrap()
            } else {
                serde_json::to_string(&value).unwrap()
            };
            let mut acc = PartialJson::new();
            for fragment in fragments(&text, &indexes) {
                acc.push(fragment);
                if let Some(partial) = acc.snapshot() {
                    prop_assert!(
                        compatible(&partial, &value),
                        "snapshot {partial} of {:?} does not fit {value}",
                        acc.as_str(),
                    );
                }
            }
            prop_assert_eq!(acc.snapshot(), Some(value.clone()));
            prop_assert_eq!(acc.finish().unwrap(), value);
        }

        #[test]
        fn every_prefix_of_a_valid_document_gives_a_fitting_snapshot(value in json_value()) {
            let text = serde_json::to_string(&value).unwrap();
            for (cut, _) in text.char_indices().skip(1) {
                let mut acc = PartialJson::new();
                acc.push(&text[..cut]);
                if let Some(partial) = acc.snapshot() {
                    prop_assert!(
                        compatible(&partial, &value),
                        "snapshot {partial} of {:?} does not fit {value}",
                        &text[..cut],
                    );
                }
            }
        }

        #[test]
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the test only checks that these return"
        )]
        fn arbitrary_text_never_panics(
            text in prop_oneof![any::<String>(), "[\\[\\]{}\",:\\\\0-9a-z.eE+ -]{0,64}"],
        ) {
            let mut acc = PartialJson::new();
            acc.push(&text);
            let _ = acc.snapshot();
            let _ = acc.finish();
        }
    }
}
