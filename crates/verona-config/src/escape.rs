//! TOML text that is safe to print. Owned by #1254 (Escape control
//! characters that a checkout puts into configuration messages).
//!
//! The TOML writer escapes the ASCII control characters. It leaves U+0080 to
//! U+009F and the characters that change the direction of text as they are,
//! because TOML allows them in a string. [`escape_toml`] escapes those too.

use verona_types::escape::Escaped;

/// Escapes the control characters and direction overrides in `text`, which
/// is TOML from the `toml` or `toml_edit` writer. The result has the same
/// keys and values.
///
/// A literal string has no escapes, so one that needs them becomes a basic
/// string. Text without such characters is returned as it is. The text has no
/// comments, because a quote in one would look like the start of a string.
///
/// ```
/// use verona_config::escape::escape_toml;
///
/// assert_eq!(escape_toml("a = \"\u{9b}2J\""), r#"a = "\u009B2J""#);
/// assert_eq!(escape_toml("a = 'C:\\\u{9b}'"), r#"a = "C:\\\u009B""#);
/// assert_eq!(escape_toml(r"a = 'C:\new'"), r"a = 'C:\new'");
/// ```
#[must_use]
pub fn escape_toml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(['"', '\'']) {
        let (before, strings) = rest.split_at(start);
        let Some(len) = string_len(strings) else {
            break;
        };
        let (string, after) = strings.split_at(len);
        out.push_str(before);
        if string.starts_with('\'') && Escaped::block(string).to_string() != string {
            let quotes = if string.starts_with("'''") { 3 } else { 1 };
            let delimiter = "\"".repeat(quotes);
            let content = &string[quotes..string.len() - quotes];
            out.push_str(&delimiter);
            out.push_str(&content.replace('\\', r"\\").replace('"', r#"\""#));
            out.push_str(&delimiter);
        } else {
            out.push_str(string);
        }
        rest = after;
    }
    out.push_str(rest);
    Escaped::block(out).to_string()
}

/// The length of the TOML string that `text` starts with, quotes included, or
/// `None` when it does not end.
fn string_len(text: &str) -> Option<usize> {
    let quote = &text[..1];
    let delimiter = ["\"\"\"", "'''"]
        .into_iter()
        .find(|triple| text.starts_with(triple))
        .unwrap_or(quote);
    let mut at = delimiter.len();
    while let Some(ch) = text[at..].chars().next() {
        if text[at..].starts_with(delimiter) {
            at += delimiter.len();
            // The content of a multi-line string can end with quotes.
            while delimiter.len() == 3 && text[at..].starts_with(quote) {
                at += 1;
            }
            return Some(at);
        }
        at += ch.len_utf8();
        if ch == '\\' && quote == "\"" {
            at += text[at..].chars().next().map_or(0, char::len_utf8);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::KeyPath;
    use proptest::prelude::*;
    use toml::{Table, Value};

    fn escapes(text: &str) -> bool {
        Escaped::block(text).to_string() != text
    }

    /// Text made of the characters that the writer and the scan treat
    /// differently, and one ordinary letter outside ASCII.
    fn text() -> impl Strategy<Value = String> {
        "[a'\"\\\\#=\\[\\]{}, .\n\t\r\u{1b}\u{7f}\u{9b}\u{202e}\u{2028}é]{0,8}"
    }

    fn table() -> impl Strategy<Value = Table> {
        let value = prop_oneof![
            any::<i64>().prop_map(Value::from),
            text().prop_map(Value::from)
        ]
        .prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map(text(), inner, 0..4)
                    .prop_map(|map| Value::Table(map.into_iter().collect())),
            ]
        });
        prop::collection::btree_map(text(), value, 0..4).prop_map(|map| map.into_iter().collect())
    }

    proptest! {
        #[test]
        fn escaped_toml_keeps_every_key_and_value(table in table()) {
            for written in [
                toml::to_string_pretty(&table).expect("TOML"),
                toml::to_string(&table).expect("TOML"),
                format!("value = {}", Value::Table(table.clone())),
            ] {
                let escaped = escape_toml(&written);
                prop_assert!(!escapes(&escaped), "{escaped}");
                if !escapes(&written) {
                    prop_assert_eq!(&escaped, &written);
                }
                let expected: Table = toml::from_str(&written).expect("TOML");
                let read: Table = toml::from_str(&escaped).expect("TOML");
                prop_assert_eq!(read, expected);
            }
        }

        #[test]
        fn a_displayed_key_path_parses_to_the_same_path(
            segments in prop::collection::vec(text(), 1..4)
        ) {
            let path = KeyPath::new(segments);
            let shown = path.to_string();
            prop_assert!(!escapes(&shown) && !shown.contains('\n'), "{shown}");
            prop_assert_eq!(KeyPath::parse(&shown).expect("a key"), path);
        }
    }

    #[test]
    fn a_string_that_does_not_end_is_still_escaped() {
        for quote in ["'", "\"", "'''", "\"\"\""] {
            let text = format!("a = {quote}\u{9b}");
            assert_eq!(escape_toml(&text), format!(r"a = {quote}\u009B"));
        }
        assert_eq!(escape_toml("a = \"\\"), "a = \"\\");
    }

    #[test]
    fn a_literal_string_becomes_a_basic_string_only_when_it_needs_an_escape() {
        for (written, expected) in [
            (r#"a = 'say "é"'"#, r#"a = 'say "é"'"#),
            ("a = 'say \"\u{9b}\"'", r#"a = "say \"\u009B\"""#),
            ("a = '''\n\\\u{202e}'''", "a = \"\"\"\n\\\\\\u202E\"\"\""),
            // Quotes at the end of a multi-line string belong to it.
            ("a = '''\n\\\u{9b}''''", "a = \"\"\"\n\\\\\\u009B'\"\"\""),
        ] {
            assert_eq!(escape_toml(written), expected);
            let table = |text: &str| toml::from_str::<Table>(text).expect("TOML");
            assert_eq!(table(expected), table(written));
        }
    }
}
