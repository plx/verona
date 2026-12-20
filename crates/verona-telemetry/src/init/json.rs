//! Match credentials in the strings of a formatted JSON event (#1148, #1162).

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::{Deserializer, Value};
use verona_types::secret::{REDACTED, Scrubber};

fn withheld<'a>() -> Cow<'a, str> {
    Cow::Owned(format!(
        "{}\n",
        serde_json::json!({"fields": {"message": REDACTED}})
    ))
}

/// A hook can supply an entirely new line, even by borrowing a static string.
/// Never recover from malformed output by writing the original event.
pub(super) fn checked<'a>(mut output: Cow<'a, str>, original: &str) -> Cow<'a, str> {
    if output == original {
        return output;
    }
    let record = output
        .strip_suffix("\r\n")
        .or_else(|| output.strip_suffix('\n'))
        .unwrap_or(&output);
    if record.contains(['\r', '\n'])
        || !serde_json::from_str::<Value>(record).is_ok_and(|value| value.is_object())
    {
        return withheld();
    }
    if !output.ends_with('\n') {
        output.to_mut().push('\n');
    }
    output
}

pub(super) fn scrub<'a>(secrets: &Scrubber, line: &'a str) -> Cow<'a, str> {
    // Most lines have neither a known spelling nor an escape that could
    // hide one. No need to visit individual values in that case.
    if secrets.is_empty()
        || (!line.contains('\\') && matches!(secrets.redact(line), Cow::Borrowed(_)))
    {
        return Cow::Borrowed(line);
    }
    replace_strings(secrets, line).unwrap_or_else(withheld)
}

#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

// The formatter supplies the JSON structure. Let serde_json decode each
// string and locate its end. Replace only changed string values so even
// repeated keys, field order and the exact numeric spellings survive.
fn replace_strings<'a>(secrets: &Scrubber, line: &'a str) -> Option<Cow<'a, str>> {
    let mut output = String::new();
    let mut copied = 0;
    let mut cursor = 0;
    let mut depth = 0_usize;
    let mut metadata = false;
    while let Some(offset) = line[cursor..].find('"') {
        let start = cursor + offset;
        let between = &line[cursor..start];
        for byte in between.bytes() {
            match byte {
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.checked_sub(1)?,
                _ => {}
            }
        }
        let mut tokens = Deserializer::from_str(&line[start..]).into_iter::<Text<'_>>();
        let Text(text) = tokens.next()?.ok()?;
        cursor = start + tokens.byte_offset();
        if line[cursor..].trim_ascii_start().starts_with(':') {
            // The formatter owns these two envelope values. Fields of
            // the same names inside events and spans still need scrubbing.
            metadata = depth == 1 && matches!(&*text, "timestamp" | "level");
            continue;
        }
        if metadata && depth == 1 && between.trim_ascii() == ":" {
            continue;
        }
        if let Cow::Owned(clean) = secrets.redact_log(&text) {
            output.push_str(&line[copied..start]);
            output.push_str(&serde_json::to_string(&clean).ok()?);
            copied = cursor;
        }
    }
    if copied == 0 {
        return Some(Cow::Borrowed(line));
    }
    output.push_str(&line[copied..]);
    Some(Cow::Owned(output))
}
