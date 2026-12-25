//! A path that servers spell differently as a URI, and how they do it (#1433,
//! #1448).

/// A folder and file name with characters of each kind that a URI may not hold,
/// among them the three that a URL may, and a percent sign that encodes nothing.
/// Only some servers encode the parentheses. The letter is one that no file
/// system stores in another form.
pub(crate) const NAME: &str = "(a)[b]|c ø^{d}%";

/// Arguments for the scripted servers. Each `--spell=FROM:TO` replaces a part
/// of the URIs that the server sends back.
pub(crate) const SPELLINGS: [&[&str]; 5] = [
    // As Verona wrote them.
    &[],
    // As a URL library leaves them.
    &["--spell=%5B:[", "--spell=%5D:]", "--spell=%7C:|"],
    // As a server writes them that puts `file://` before the path.
    &[
        "--spell=%5B:[",
        "--spell=%5D:]",
        "--spell=%7C:|",
        "--spell=%20: ",
        "--spell=%C3%B8:ø",
        "--spell=%5E:^",
        "--spell=%7B:{",
        "--spell=%7D:}",
        "--spell=%25:%",
    ],
    &["--spell=%5B:%5b", "--spell=%5D:%5d", "--spell=%7C:%7c"],
    // As clangd and VS Code's library write them.
    &["--spell=(:%28", "--spell=):%29"],
];
