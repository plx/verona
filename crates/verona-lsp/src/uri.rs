//! The URIs that name files to a language server (#1433, #1448).
//!
//! A URI may percent-encode any character of a path, with hexadecimal digits
//! in either case, and servers differ in what they encode. So one file has
//! many URIs. Verona writes one of them, and compares a URI that a server sent
//! by its [`FileKey`], never by its text.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use lsp_types::Uri;
use serde_json::{Map, Value};
use url::Url;

/// Percent-encodes every character that a URI may not hold where it stands.
///
/// [`Url`] leaves `[`, `]` and `|` in a path, and a server may leave any
/// character. [`Uri`] then rejects the whole text.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn encode(uri: &str) -> String {
    let bytes = uri.as_bytes();
    // Brackets belong only around the address of a host, before the path.
    let host_end = uri
        .split_once(':')
        .and_then(|(_, rest)| rest.strip_prefix("//"))
        .map_or(0, |rest| {
            uri.len() - rest.len() + rest.find(['/', '?', '#']).unwrap_or(rest.len())
        });
    let mut fragment = false;
    let mut encoded = String::with_capacity(uri.len());
    for (at, byte) in uri.bytes().enumerate() {
        let allowed = match byte {
            b'[' | b']' => at < host_end,
            // Only the first one starts a fragment.
            b'#' => !std::mem::replace(&mut fragment, true),
            b'%' => bytes
                .get(at + 1..at + 3)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit)),
            _ => byte.is_ascii_alphanumeric() || b"-._~:/?@!$&'()*+,;=".contains(&byte),
        };
        if allowed {
            encoded.push(char::from(byte));
        } else {
            // Writing to a string cannot fail.
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// The URI that names the file at `path` to a server, or `None` if there is
/// none, as for a relative path.
pub(crate) fn from_path(path: &Path) -> Option<Uri> {
    // Neither error says more than that no URI names the path.
    let url = Url::from_file_path(path).ok()?;
    encode(url.as_str()).parse().ok()
}

/// The path of the local file that a URI names, however it is spelled, or
/// `None` if it names something else.
pub(crate) fn to_path(uri: &Uri) -> Option<PathBuf> {
    // A URI that is no URL, or a `file` URL without a path, names no file.
    let url = Url::parse(uri.as_str()).ok()?;
    if url.scheme() != "file"
        || url.host_str().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.to_file_path().ok()?;
    // `Url` adds a slash to a path that ends in a letter and `|` or `:`, as a
    // drive does. The components leave it out.
    Some(path.components().collect())
}

/// Identifies a document. Two URIs that name one file have the same key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FileKey {
    Path(PathBuf),
    /// A URI that names no local file.
    Other(Uri),
}

impl From<&Uri> for FileKey {
    fn from(uri: &Uri) -> Self {
        to_path(uri).map_or_else(|| Self::Other(uri.clone()), Self::Path)
    }
}

/// Encodes what [`Uri`] rejects in the URIs of a server's message. Without
/// this, one such URI would cost the whole message.
///
/// Only the fields that hold a URI change, not text such as a proposed edit.
/// Nor does `data`, which goes back to the server as it came.
pub(crate) fn accept(message: &mut Value) {
    match message {
        Value::Array(items) => items.iter_mut().for_each(accept),
        Value::Object(fields) => {
            for (name, value) in fields {
                match (name.as_str(), value) {
                    ("data", _) => {}
                    (
                        "uri" | "targetUri" | "oldUri" | "newUri" | "scopeUri" | "href",
                        Value::String(uri),
                    ) => {
                        if let Some(accepted) = accepted(uri) {
                            *uri = accepted;
                        }
                    }
                    // The names in this object are URIs too.
                    ("changes", Value::Object(changes)) => {
                        let renamed: Map<_, _> = changes
                            .iter()
                            .map(|(uri, edits)| {
                                let uri = accepted(uri).unwrap_or_else(|| uri.clone());
                                (uri, edits.clone())
                            })
                            .collect();
                        // If the server named one file in both spellings, one
                        // list of edits would replace the other. Leave them,
                        // so that the proposal fails whole.
                        if renamed.len() == changes.len() {
                            *changes = renamed;
                        }
                    }
                    (_, value) => accept(value),
                }
            }
        }
        _ => {}
    }
}

/// The text to use for a URI that [`Uri`] rejects.
fn accepted(uri: &str) -> Option<String> {
    uri.parse::<Uri>().is_err().then(|| encode(uri))
}

#[cfg(test)]
mod tests {
    use lsp_types::WorkspaceEdit;
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn uri(text: &str) -> Uri {
        text.parse().unwrap()
    }

    proptest! {
        #[test]
        fn a_path_survives_the_trip_through_its_uri(
            names in prop::collection::vec("[^/\0]{1,12}", 1..5),
        ) {
            prop_assume!(names.iter().all(|name| name != "." && name != ".."));
            let path = Path::new("/").join(names.join("/"));
            let uri = from_path(&path).unwrap();
            prop_assert_eq!(to_path(&uri).unwrap().into_os_string(), path.into_os_string());
        }
    }

    #[test]
    fn every_printable_character_has_a_place_in_a_uri() {
        for character in (' '..='~').filter(|character| *character != '/') {
            // The second path ends as a drive letter does.
            for path in [format!("/w/{character}.c"), format!("/w/a{character}")] {
                let uri = from_path(Path::new(&path)).unwrap();
                let back = to_path(&uri).unwrap();
                assert_eq!(back.to_str(), Some(path.as_str()), "{uri:?}");
            }
        }
        assert_eq!(
            from_path(Path::new("/w/[a]|b.c")).unwrap().as_str(),
            "file:///w/%5Ba%5D%7Cb.c"
        );
        assert_eq!(from_path(Path::new("[a].c")), None);
    }

    #[test]
    fn a_key_is_the_same_for_each_spelling_of_one_file_and_no_other() {
        let key = |text| FileKey::from(&uri(text));
        let written = FileKey::from(&from_path(Path::new("/w/[a] (b).c")).unwrap());
        for spelling in [
            "file:///w/%5Ba%5D%20(b).c",
            "file:///w/%5ba%5d%20%28b%29.c",
            "file:///%77/%5Ba%5D%20(b)%2Ec",
        ] {
            assert_eq!(key(spelling), written, "{spelling}");
        }
        for other in [
            // The file `%5Ba%5D (b).c`, whose own name has the percent signs.
            "file:///w/%255Ba%255D%20(b).c",
            "file:///w/a%20(b).c",
            "file://host/w/%5Ba%5D%20(b).c",
            "file:///w/%5Ba%5D%20(b).c?version=1",
            "file:///w/%5Ba%5D%20(b).c#L1",
            "untitled:/w/%5Ba%5D%20(b).c",
        ] {
            assert_ne!(key(other), written, "{other}");
        }
        assert_eq!(key("untitled:a"), key("untitled:a"));
        assert_ne!(key("untitled:a"), key("untitled:b"));
    }

    proptest! {
        /// A server may leave any character that does not end the path.
        #[test]
        fn a_path_without_any_encoding_names_the_same_file(
            names in prop::collection::vec("[^/\0%?#]{1,12}|%|%[g-z]|[a-z]%[0-9]", 1..5),
        ) {
            prop_assume!(names.iter().all(|name| name != "." && name != ".."));
            let path = format!("/{}", names.join("/"));
            let encoded = encode(&format!("file://{path}"));
            prop_assert_eq!(&encode(&encoded), &encoded);
            prop_assert_eq!(to_path(&uri(&encoded)), Some(PathBuf::from(path)));
        }
    }

    #[test]
    fn only_what_a_uri_may_not_hold_is_encoded() {
        for (text, encoded) in [
            (
                "file:///w/a b\té^{}.c",
                "file:///w/a%20b%09%C3%A9%5E%7B%7D.c",
            ),
            (r#"file:///w/\"<`>.c"#, "file:///w/%5C%22%3C%60%3E.c"),
            // What is encoded stays, and a percent sign that encodes nothing is one.
            (
                "file:///w/%5b %c3%A9 5% %4 %zz",
                "file:///w/%5b%20%c3%A9%205%25%20%254%20%25zz",
            ),
            ("untitled:My file", "untitled:My%20file"),
            ("a [b]", "a%20%5Bb%5D"),
            // An address keeps its brackets, and one `#` starts a fragment.
            (
                "http://[::1]:8/[a] b?[c]#d#e",
                "http://[::1]:8/%5Ba%5D%20b?%5Bc%5D#d%23e",
            ),
            ("http://[::1]? ", "http://[::1]?%20"),
            ("untitled:a://[b] ", "untitled:a://%5Bb%5D%20"),
        ] {
            assert!(text.parse::<Uri>().is_err(), "{text}");
            assert_eq!(accepted(text).as_deref(), Some(encoded), "{text}");
            assert_eq!(uri(encoded).as_str(), encoded);
        }
        let every = "file://me:a@h.x:1/-._~!$&'()*+,;=:@%5B/a?b=/?@#c/?";
        assert_eq!(encode(every), every);
        // Encoding does not make a URI of every text.
        assert!(encode("1:a").parse::<Uri>().is_err());
    }

    #[test]
    fn only_a_rejected_uri_changes_in_a_message() {
        const RAW: &str = "file:///w/[a]|b é^{c}.c";
        const ENCODED: &str = "file:///w/%5Ba%5D%7Cb%20%C3%A9%5E%7Bc%7D.c";
        let mut message = json!({"params":{
            "uri":RAW, "message":RAW, "data":{"uri":RAW},
            "items":[{"targetUri":RAW},{"oldUri":RAW,"newUri":RAW},{"scopeUri":RAW}],
            "changes":{RAW:[{"newText":RAW}],"file:///w/%5bc.c":[]},
            // Brackets are allowed around an address.
            "location":{"uri":"http://[::1]/a"},
            // The page that describes a diagnostic's code.
            "codeDescription":{"href":"https://example.org/[a] b#b|c"},
        }});
        accept(&mut message);
        assert_eq!(
            message,
            json!({"params":{
                "uri":ENCODED, "message":RAW, "data":{"uri":RAW},
                "items":[{"targetUri":ENCODED},{"oldUri":ENCODED,"newUri":ENCODED},{"scopeUri":ENCODED}],
                "changes":{ENCODED:[{"newText":RAW}],"file:///w/%5bc.c":[]},
                "location":{"uri":"http://[::1]/a"},
                "codeDescription":{"href":"https://example.org/%5Ba%5D%20b#b%7Cc"},
            }})
        );
        let both = json!({"changes":{RAW:[],ENCODED:[]}});
        let mut message = both.clone();
        accept(&mut message);
        assert_eq!(message, both);
        assert!(serde_json::from_value::<WorkspaceEdit>(message).is_err());
    }
}
