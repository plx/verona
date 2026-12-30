//! How commands print text and JSON that a checkout, a provider or a recorded
//! session can supply (#1262).
//!
//! Such text can hold characters that control a terminal, change the direction
//! of the text around them or add a line that looks like Verona's own. A
//! command shows a name, a path or a whole row through [`Escaped::line`] and
//! text with lines of its own through [`Escaped::block`], or through [`lines`]
//! if a file or a model wrote its line endings. It writes JSON with
//! [`write_json`] or [`write_json_pretty`], which a parser reads back as the
//! original values.
//!
//! [`Output::write_original`] is for the two texts whose exact bytes a file or
//! another program needs: the model's answer and a recorded request. It
//! escapes them only on a terminal.
//!
//! [`tell`] writes a message to standard error, which can be closed (#1479).
//! [`shown_after`] is for an answer that a command cannot write although it has
//! already changed something (#1498).

use std::fmt::Display;
use std::io::{self, IsTerminal, Write};

use anyhow::{Context, Result};
use serde::Serialize;
use verona_types::escape::Escaped;

/// A command's standard output, which knows whether it is a terminal.
pub(crate) struct Output<W> {
    out: W,
    terminal: bool,
}

impl<W: Write + IsTerminal> Output<W> {
    pub(crate) fn new(out: W) -> Self {
        let terminal = out.is_terminal();
        Self { out, terminal }
    }
}

impl<W: Write> Output<W> {
    /// Output that a test reads back, as a terminal or a pipe would get it.
    #[cfg(test)]
    pub(crate) const fn for_test(out: W, terminal: bool) -> Self {
        Self { out, terminal }
    }

    /// Writes `bytes` and a line break. A file or a pipe gets the bytes as they
    /// are. A terminal shows its control characters as escapes, keeps line
    /// breaks and tabs, and shows U+FFFD for bytes that are not UTF-8.
    pub(crate) fn write_original(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.terminal {
            let text = String::from_utf8_lossy(bytes);
            self.out.write_all(lines(&text).as_bytes())?;
        } else {
            self.out.write_all(bytes)?;
        }
        writeln!(self.out)
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Writes `verona <command>: <message>` and a line break to standard error. The
/// caller escapes the message.
///
/// If nobody reads standard error any more, the message is lost and the command
/// goes on. `eprintln!` would panic, and the exit code of the panic would
/// replace the one that the command documents.
pub(crate) fn tell(command: &str, message: impl Display) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "there is nowhere left to report the failure"
    )]
    let _ = writeln!(io::stderr(), "verona {command}: {message}");
}

/// Passes on `shown`, the result of writing an answer. If that failed, the error
/// also says what the command had changed by then: `<change>, but could not show
/// <answer>`. The exit code alone would look as if nothing was changed.
///
/// `change` holds no part of a credential.
pub(crate) fn shown_after(
    change: impl Display,
    answer: &str,
    shown: Result<(), impl Into<anyhow::Error>>,
) -> Result<()> {
    shown
        .map_err(Into::into)
        .with_context(|| format!("{change}, but could not show {answer}"))
}

/// Shows `text` with its line breaks and tabs, and its other control characters
/// as escapes. A line can also end with `\r\n`, as in a file from Windows. Any
/// other `\r` is an escape, because it lets a line overwrite itself.
pub(crate) fn lines(text: &str) -> String {
    let parts = text.split("\r\n");
    let shown: Vec<_> = parts.map(|part| Escaped::block(part).to_string()).collect();
    shown.join("\r\n")
}

/// Writes JSON on one line. Only a string in it can hold a character to
/// escape, and a JSON parser reads the escape back as that character.
pub(crate) fn write_json(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string(value)?;
    writeln!(out, "{}", Escaped::line(text))?;
    Ok(())
}

/// Writes indented JSON, escaped as [`write_json`] does.
pub(crate) fn write_json_pretty(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(out, "{}", Escaped::block(text))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::{Value, json};

    proptest! {
        #[test]
        fn json_is_safe_to_print_and_reads_back_as_the_original_value(
            key in any::<String>(), text in any::<String>(), hostile in "[\u{1b}\u{9b}\u{202e}\n\t\"\\\\é]{0,8}",
        ) {
            let value = json!({(key): [text, hostile], "n": 1});
            let mut line = Vec::new();
            write_json(&mut line, &value).unwrap();
            let line = String::from_utf8(line).unwrap();
            prop_assert_eq!(line.lines().count(), 1);
            prop_assert_eq!(Escaped::block(&line).to_string(), line.as_str());
            prop_assert_eq!(&serde_json::from_str::<Value>(&line).unwrap(), &value);

            let mut pretty = Vec::new();
            write_json_pretty(&mut pretty, &value).unwrap();
            let pretty = String::from_utf8(pretty).unwrap();
            prop_assert_eq!(Escaped::block(&pretty).to_string(), pretty.as_str());
            prop_assert_eq!(&serde_json::from_str::<Value>(&pretty).unwrap(), &value);
        }

        #[test]
        fn only_a_terminal_changes_the_original_bytes(bytes in any::<Vec<u8>>()) {
            let written = |terminal| {
                let mut out = Output::for_test(Vec::new(), terminal);
                out.write_original(&bytes).unwrap();
                out.out
            };
            prop_assert_eq!(written(false), [&bytes[..], b"\n"].concat());
            let shown = String::from_utf8(written(true)).unwrap().replace("\r\n", "\n");
            prop_assert_eq!(Escaped::block(&shown).to_string(), shown.as_str());
        }
    }

    #[test]
    fn a_terminal_keeps_line_breaks_tabs_and_ordinary_text() {
        let mut out = Output::for_test(Vec::new(), true);
        out.write_original("é\tone\n  two\u{1b}[2J\u{9b}\u{202e}\r\nno\rok\r\r\n".as_bytes())
            .unwrap();
        assert_eq!(
            String::from_utf8(out.out).unwrap(),
            "é\tone\n  two\\u001B[2J\\u009B\\u202E\r\nno\\rok\\r\r\n\n"
        );
    }
}
