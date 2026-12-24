//! A path that servers spell differently as a URI, and how they do it (#1433).

/// A folder and file name with each character that a URL may hold and a URI
/// may not. Only some servers encode the parentheses.
pub(crate) const NAME: &str = "(a)[b]|c";

/// Arguments for the scripted servers. Each `--spell=FROM:TO` replaces a part
/// of the URIs that the server sends back.
pub(crate) const SPELLINGS: [&[&str]; 4] = [
    // As Verona wrote them.
    &[],
    // As a URL library leaves them.
    &["--spell=%5B:[", "--spell=%5D:]", "--spell=%7C:|"],
    &["--spell=%5B:%5b", "--spell=%5D:%5d", "--spell=%7C:%7c"],
    // As clangd and VS Code's library write them.
    &["--spell=(:%28", "--spell=):%29"],
];
