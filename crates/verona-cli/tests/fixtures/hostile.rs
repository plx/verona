//! A name that could control the terminal of whoever lists it (#1262).

use verona_types::escape::Escaped;

/// ESC and U+009B each start a control sequence, U+202E reverses the text
/// after it, and the line break starts a line that Verona did not write.
pub(super) const NAME: &str = "é\u{1b}[2J\u{9b}2J\u{202e}é\nForged line";

/// How a row of text shows [`NAME`].
pub(super) const SHOWN: &str = r"é\u001B[2J\u009B2J\u202Eé\nForged line";

/// The output of a command, once no character in it can control a terminal and
/// no line in it is the one that [`NAME`] tries to add.
pub(super) fn printed(output: Vec<u8>) -> String {
    let text = String::from_utf8(output).expect("UTF-8 output");
    assert_eq!(Escaped::block(&text).to_string(), text);
    assert!(
        !text.lines().any(|line| line.starts_with("Forged line")),
        "{text}"
    );
    text
}
