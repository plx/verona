//! The URIs that name files to a language server (#1433).
//!
//! A URI may percent-encode any character of a path, with hexadecimal digits
//! in either case, and servers differ in what they encode. So one file has
//! many URIs. Verona writes one of them, and compares a URI that a server sent
//! by its [`FileKey`], never by its text.

use std::path::{Path, PathBuf};

use lsp_types::Uri;
use serde_json::{Map, Value};
use url::Url;

/// What a URL may hold in its path and a URI may not. [`Url`] and some servers
/// leave these characters as they are, and [`Uri`] then rejects the whole text.
const ENCODED: [(char, &str); 3] = [('[', "%5B"), (']', "%5D"), ('|', "%7C")];

fn encode(uri: &str) -> String {
    ENCODED
        .iter()
        .fold(uri.to_owned(), |uri, (character, code)| {
            uri.replace(*character, code)
        })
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
/// this, one such URI would cost the whole reply, or the connection if a
/// notification has it.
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

    #[test]
    fn only_a_rejected_uri_changes_in_a_message() {
        const RAW: &str = "file:///w/[a]|b.c";
        const ENCODED: &str = "file:///w/%5Ba%5D%7Cb.c";
        let mut message = json!({"params":{
            "uri":RAW, "message":RAW, "data":{"uri":RAW},
            "items":[{"targetUri":RAW},{"oldUri":RAW,"newUri":RAW},{"scopeUri":RAW}],
            "changes":{RAW:[{"newText":RAW}],"file:///w/%5bc.c":[]},
            // Brackets are allowed around an address.
            "location":{"uri":"http://[::1]/a"},
            // The page that describes a diagnostic's code.
            "codeDescription":{"href":"https://example.org/[a]#b|c"},
        }});
        accept(&mut message);
        assert_eq!(
            message,
            json!({"params":{
                "uri":ENCODED, "message":RAW, "data":{"uri":RAW},
                "items":[{"targetUri":ENCODED},{"oldUri":ENCODED,"newUri":ENCODED},{"scopeUri":ENCODED}],
                "changes":{ENCODED:[{"newText":RAW}],"file:///w/%5bc.c":[]},
                "location":{"uri":"http://[::1]/a"},
                "codeDescription":{"href":"https://example.org/%5Ba%5D#b%7Cc"},
            }})
        );
        let both = json!({"changes":{RAW:[],ENCODED:[]}});
        let mut message = both.clone();
        accept(&mut message);
        assert_eq!(message, both);
        assert!(serde_json::from_value::<WorkspaceEdit>(message).is_err());
    }
}
