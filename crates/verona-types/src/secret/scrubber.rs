//! Match known secrets in log lines, tool output and cassette bodies (#755, #1162).
//!
//! # Rules
//!
//! Keep every spelling in a `Secret`. An explicit credential may be short.
//! A value inferred from other data needs at least eight bytes. Ignore blanks
//! in both cases. Never search text inserted by the scrubber.
//! [`StreamScrubber`] decides matches on the original bytes across chunks.
//! Finish the stream to publish its tail or drop it to discard pending chunks.
//! Only log sinks need the additional spellings produced by checked fields.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fmt;
use std::sync::OnceLock;

use super::{ExposeSecret, REDACTED, Secret};
use crate::log_escape;

/// A set of distinct secrets and their JSON and Rust `Debug` spellings.
///
/// ```
/// use verona_types::secret::{Scrubber, Secret};
///
/// let mut scrubber = Scrubber::default();
/// scrubber.add_credential(&Secret::new("a!"));
/// assert_eq!(scrubber.redact("token a!"), "token [REDACTED]");
/// assert!(scrubber.contains_bytes(b"\xffa!"));
/// ```
#[derive(Clone, Default)]
pub struct Scrubber {
    // Longest first. One spelling may be both an escaped form and a literal.
    patterns: Vec<Pattern>,
    // Generated only for sinks, invalidated on each new registration.
    checked: OnceLock<Vec<Pattern>>,
}

#[derive(Clone)]
struct Pattern {
    value: Secret,
    literal: bool,
}

impl fmt::Debug for Scrubber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scrubber")
            .field("secrets", &self.len())
            .finish()
    }
}

impl Scrubber {
    /// Minimum length of a value inferred from a header, query or other text.
    pub const MIN_LEARNED_BYTES: usize = 8;

    /// Register a possible secret. Returns whether a new value was added.
    pub fn add(&mut self, candidate: impl Into<String>) -> bool {
        let secret = Secret::new(candidate);
        secret.expose_secret().len() >= Self::MIN_LEARNED_BYTES && self.register(secret)
    }

    /// Register a credential of any nonblank length. Returns whether it was new.
    pub fn add_credential(&mut self, credential: &Secret) -> bool {
        self.register(credential.clone())
    }

    fn register(&mut self, secret: Secret) -> bool {
        let raw = secret.expose_secret();
        if secret.is_blank() || self.literals().any(|value| value == raw) {
            return false;
        }
        self.checked.take();
        self.insert(Secret::new(json_escape(raw)), false);
        self.insert(debug_escape(raw), false);
        self.insert(secret, true);
        self.patterns
            .sort_by_key(|p| Reverse(p.value.expose_secret().len()));
        true
    }

    fn insert(&mut self, value: Secret, literal: bool) {
        if let Some(existing) = self
            .patterns
            .iter_mut()
            .find(|pattern| pattern.value.expose_secret() == value.expose_secret())
        {
            existing.literal |= literal;
        } else {
            self.patterns.push(Pattern { value, literal });
        }
    }

    fn literals(&self) -> impl Iterator<Item = &str> {
        self.patterns
            .iter()
            .filter(|p| p.literal)
            .map(|p| p.value.expose_secret())
    }

    /// The number of registered values, excluding extra escaped spellings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.literals().count()
    }

    /// Whether no values have been registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether the literal bytes of a registered value occur in binary data.
    #[must_use]
    pub fn contains_bytes(&self, bytes: &[u8]) -> bool {
        self.literals().any(|value| {
            bytes
                .windows(value.len())
                .any(|chunk| chunk == value.as_bytes())
        })
    }

    /// Match complete checked strings in a human line or decoded JSON
    /// value. Tools and cassettes use [`Self::redact`] instead.
    #[must_use]
    pub fn redact_log<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !text.contains('\\') {
            return self.redact(text);
        }
        let checked = self.checked.get_or_init(|| {
            let mut extra = Self::default();
            for raw in self.literals() {
                // Slots and JSON carry the projection. Human fields add
                // Debug quoting. Nested strings escape their own quotes.
                for quote in [None, Some('"')] {
                    if let Some(value) = checked_spelling(raw, quote) {
                        extra.insert(debug_escape(value.expose_secret()), false);
                        extra.insert(value, false);
                    }
                }
            }
            extra
                .patterns
                .sort_by_key(|p| Reverse(p.value.expose_secret().len()));
            extra.patterns
        });
        self.redact_text(text, checked)
    }

    /// Replace each secret with [`REDACTED`], borrowing unchanged text.
    #[must_use]
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redact_text(text, &[])
    }

    fn redact_text<'a>(&self, text: &'a str, checked: &[Pattern]) -> Cow<'a, str> {
        // Most log lines are clean. Use the standard substring search to
        // avoid comparing every spelling at every byte on this path.
        if !self
            .patterns
            .iter()
            .chain(checked)
            .any(|p| text.contains(p.value.expose_secret()))
        {
            return Cow::Borrowed(text);
        }
        match self.replace(text.as_bytes(), checked) {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            // Both patterns and marker are UTF-8. Withhold the entire line if
            // that invariant ever breaks, including any bytes in the error.
            Cow::Owned(bytes) => {
                Cow::Owned(String::from_utf8(bytes).unwrap_or_else(|_| REDACTED.to_owned()))
            }
        }
    }

    /// Replace literal and escaped spellings without decoding the surrounding bytes.
    #[must_use]
    pub fn redact_bytes<'a>(&self, input: &'a [u8]) -> Cow<'a, [u8]> {
        self.replace(input, &[])
    }

    fn replace<'a>(&self, input: &'a [u8], checked: &[Pattern]) -> Cow<'a, [u8]> {
        if self.is_empty() {
            return Cow::Borrowed(input);
        }
        let mut coverage = Coverage::default();
        let mut output = Vec::new();
        let mut from = 0;
        for start in 0..input.len() {
            if let Some(replacement) =
                coverage.step([&self.patterns, checked], &input[start..], &[])
            {
                output.extend_from_slice(&input[from..start]);
                output.extend_from_slice(replacement);
                from = start + 1;
            }
        }
        if from == 0 {
            return Cow::Borrowed(input);
        }
        output.extend_from_slice(&input[from..]);
        Cow::Owned(output)
    }

    /// Redact a stream with the same rules as [`Self::redact_bytes`].
    #[must_use]
    pub fn into_stream(self) -> StreamScrubber {
        let lookahead = self.patterns.first().map_or(1, |longest| {
            longest.value.expose_secret().len().max(REDACTED.len())
        });
        StreamScrubber {
            scrubber: self,
            lookahead,
            coverage: Coverage::default(),
            pending: VecDeque::new(),
            chunks: VecDeque::new(),
            clean: Vec::new(),
        }
    }
}

/// Number of covered bytes still to process, including the current byte.
/// An existing marker keeps its bytes in their original chunks.
#[derive(Default)]
struct Coverage {
    covered: usize,
    preserve: usize,
}

impl Coverage {
    /// Decide one input byte. None copies it, Some replaces it. Check even
    /// covered positions since an overlapping match can extend the range.
    fn step(
        &mut self,
        patterns: [&[Pattern]; 2],
        first: &[u8],
        second: &[u8],
    ) -> Option<&'static [u8]> {
        // The two slices can be the two halves of a wrapped lookahead queue.
        let starts_with = |pattern: &[u8]| {
            let (head, tail) = pattern.split_at(pattern.len().min(first.len()));
            first.starts_with(head) && second.starts_with(tail)
        };
        let marker = REDACTED.as_bytes();
        let new_match = self.covered == 0;
        if starts_with(marker) {
            self.covered = self.covered.max(marker.len());
            if new_match {
                self.preserve = marker.len();
            }
        }
        // Each set is longest first. Overlapping matches from either
        // formatter must extend the same run on the original bytes.
        for set in patterns {
            if let Some(pattern) = set
                .iter()
                .map(|p| p.value.expose_secret().as_bytes())
                .find(|p| starts_with(p))
            {
                self.covered = self.covered.max(pattern.len());
            }
        }
        if self.covered == 0 {
            return None;
        }
        self.covered -= 1;
        if self.preserve > 0 {
            self.preserve -= 1;
            None
        } else if new_match {
            Some(marker)
        } else {
            Some(&[])
        }
    }
}

/// Redacts complete chunks with a fixed set of secrets. Buffers at most
/// the longest spelling or marker in raw bytes, plus one scrubbed chunk.
/// Call [`Self::finish`] at the end. Dropping the stream discards pending chunks.
///
/// ```
/// use verona_types::secret::Scrubber;
///
/// let mut scrubber = Scrubber::default();
/// scrubber.add("example-key");
/// let mut stream = scrubber.into_stream();
/// let mut body = Vec::new();
/// let mut save = |bytes: &[u8]| body.extend_from_slice(bytes);
/// stream.push(b"before example-", &mut save);
/// stream.push(b"key after", &mut save);
/// stream.finish(save);
/// assert_eq!(body, b"before [REDACTED] after");
/// ```
pub struct StreamScrubber {
    scrubber: Scrubber,
    lookahead: usize,
    coverage: Coverage,
    pending: VecDeque<u8>,
    // One entry per nonempty chunk with pending bytes. Count trailing empty
    // chunks separately so empty frames cannot grow the queue without bound.
    chunks: VecDeque<(usize, usize)>,
    clean: Vec<u8>,
}

impl fmt::Debug for StreamScrubber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamScrubber").finish_non_exhaustive()
    }
}

impl StreamScrubber {
    /// Queue one chunk and emit complete, scrubbed chunks in order. A match
    /// across chunks writes the marker in the chunk where the match starts.
    pub fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        if self.scrubber.is_empty() {
            emit(bytes);
            return;
        }
        if bytes.is_empty() {
            if let Some((_, empty)) = self.chunks.back_mut() {
                *empty += 1;
            } else {
                emit(bytes);
            }
            return;
        }
        self.chunks.push_back((bytes.len(), 0));
        for &byte in bytes {
            self.pending.push_back(byte);
            if self.pending.len() == self.lookahead {
                self.step(&mut emit);
            }
        }
    }

    /// Flush all received bytes, including a final short chunk. Return the
    /// original scrubber for any diagnostics associated with the stream.
    pub fn finish(mut self, mut emit: impl FnMut(&[u8])) -> Scrubber {
        while !self.pending.is_empty() {
            self.step(&mut emit);
        }
        self.scrubber
    }

    fn step(&mut self, emit: &mut impl FnMut(&[u8])) {
        let (first, second) = self.pending.as_slices();
        let replacement = self
            .coverage
            .step([&self.scrubber.patterns, &[]], first, second);
        let Some(byte) = self.pending.pop_front() else {
            return;
        };
        match replacement {
            Some(bytes) => self.clean.extend_from_slice(bytes),
            None => self.clean.push(byte),
        }
        let (left, empty) = &mut self.chunks[0];
        *left -= 1;
        if *left == 0 {
            emit(&self.clean);
            self.clean.clear();
            for _ in 0..*empty {
                emit(&[]);
            }
            self.chunks.pop_front();
        }
    }
}

fn debug_escape(raw: &str) -> Secret {
    let mut debug = format!("{raw:?}");
    // Remove the outer quotes, keeping any escaped quotes.
    debug.truncate(debug.len() - 1);
    debug.remove(0);
    Secret::new(debug)
}

fn checked_spelling(raw: &str, quote: Option<char>) -> Option<Secret> {
    let first = raw.find(|ch| log_escape(ch, quote).is_some())?;
    let mut text = raw[..first].to_owned();
    for ch in raw[first..].chars() {
        if let Some(escape) = log_escape(ch, quote) {
            text.extend(escape);
        } else {
            text.push(ch);
        }
    }
    Some(Secret::new(text))
}

/// Escapes quotes, backslashes and control characters as `serde_json` does.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn json_escape(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escape_matches_json_strings() {
        assert_eq!(json_escape("a\"b\\c\n\t\u{1}"), r#"a\"b\\c\n\t\u0001"#);
        let controls: String = ('\0'..=' ').collect();
        let raw = format!("é'\\\"{controls}");
        let json = serde_json::to_string(&raw).expect("a JSON string");
        assert_eq!(json_escape(&raw), json[1..json.len() - 1]);
    }

    #[test]
    fn only_heuristic_values_need_eight_bytes() {
        let mut scrubber = Scrubber::default();
        assert!(!scrubber.add("1234567"));
        assert!(!scrubber.add("        "));
        assert!(!scrubber.add_credential(&Secret::new(" \t\n")));
        assert!(scrubber.is_empty());
        assert!(scrubber.add("éééé"));
        assert!(scrubber.add_credential(&Secret::new("a!")));
        assert!(!scrubber.add_credential(&Secret::new("a!")));
        assert_eq!(
            scrubber.redact("a! éééé 1234567"),
            "[REDACTED] [REDACTED] 1234567"
        );
        assert_eq!(format!("{scrubber:?}"), "Scrubber { secrets: 2 }");
        assert!(matches!(scrubber.redact("safe"), Cow::Borrowed(_)));
    }

    #[test]
    fn raw_json_and_debug_form_one_secret_until_registered_separately() {
        let mut scrubber = Scrubber::default();
        let raw = "ab\"c\\d\nef\u{1}gh";
        assert!(scrubber.add_credential(&Secret::new(raw)));
        let json = serde_json::to_string(raw).unwrap();
        let debug = format!("{raw:?}");
        assert_ne!(json, debug);
        for escaped in [json, debug] {
            assert_eq!(scrubber.redact(&escaped), "\"[REDACTED]\"");
            assert!(!scrubber.contains_bytes(escaped.as_bytes()));
            assert!(scrubber.add_credential(&Secret::new(&escaped[1..escaped.len() - 1])));
            assert!(scrubber.contains_bytes(escaped.as_bytes()));
        }
        assert_eq!(scrubber.redact(raw), REDACTED);
        assert_eq!(scrubber.len(), 3);
    }

    #[test]
    fn only_log_sinks_match_checked_spellings_and_count_them_once() {
        let raw = "α\"q\\tail\nend\u{1}";
        let projected = r#"α"q\tail\nend\u{1}"#;
        let nested = r#"α\"q\\tail\nend\u{1}"#;
        let mut logs = Scrubber::default();
        assert!(logs.add(raw));
        assert!(!logs.add_credential(&Secret::new(raw)));
        assert_eq!(logs.redact(nested), REDACTED);
        assert_eq!(logs.redact_log(projected), REDACTED);
        assert_eq!(logs.redact(projected), projected);
        assert_eq!(logs.len(), 1);
        for value in [projected, nested] {
            let field = format!("{value:?}");
            assert_eq!(logs.redact(&field), field);
            assert_eq!(logs.redact_log(&field), format!("{REDACTED:?}"));
            assert!(!logs.contains_bytes(value.as_bytes()));
        }
        assert!(logs.add(projected));
        assert!(logs.contains_bytes(projected.as_bytes()));
        assert_eq!(logs.len(), 2);
    }

    #[test]
    fn short_checked_credentials_still_cover_overlaps_in_original_text() {
        let mut logs = Scrubber::default();
        assert!(!logs.add("a\n"));
        assert_eq!(logs.redact_log(r"a\\n"), r"a\\n");
        assert!(logs.add_credential(&Secret::new("a\n")));
        assert_eq!(logs.redact_log(r"a\\n"), REDACTED);
        assert!(logs.add_credential(&Secret::new("nb")));
        assert_eq!(logs.redact_log(r"z a\\nb y"), "z [REDACTED] y");
        assert_eq!(logs.redact_log(r"z a\nb y"), "z [REDACTED] y");
    }

    #[test]
    fn clean_text_is_borrowed_and_every_spelling_reaches_the_byte_matcher() {
        let mut scrubber = Scrubber::default();
        for token in ["first-key", "é\u{1}", "a!"] {
            scrubber.add_credential(&Secret::new(token));
        }
        let clean = "é [REDACTED] first-ke";
        assert!(matches!(scrubber.redact(clean), Cow::Borrowed(_)));
        for spelling in ["first-key", "é\u{1}", "é\\u0001", "é\\u{1}", "a!"] {
            let line = format!("{clean} {spelling}");
            assert_eq!(scrubber.redact(&line), format!("{clean} {REDACTED}"));
        }
    }

    #[test]
    fn overlapping_matches_cover_the_union_and_adjacent_matches_stay_separate() {
        let mut scrubber = Scrubber::default();
        for value in ["abc", "bcdefghijk"] {
            scrubber.add_credential(&Secret::new(value));
        }
        assert_eq!(scrubber.redact("abcdefghijk"), REDACTED);
        for value in ["abcdefgh", "jk!"] {
            scrubber.add_credential(&Secret::new(value));
        }
        assert_eq!(
            scrubber.redact("x abcdefghijk!abc y"),
            "x [REDACTED][REDACTED] y"
        );
        assert_eq!(scrubber.redact("abcabcdefgh"), "[REDACTED][REDACTED]");
        assert_eq!(scrubber.redact("ab"), "ab");
        assert_eq!(
            scrubber.redact_bytes(b"\xffabcdefghi\xfe").as_ref(),
            b"\xff[REDACTED]i\xfe"
        );
    }

    #[test]
    fn marker_text_is_stable_without_exempting_overlapping_credentials() {
        let mut scrubber = Scrubber::default();
        for value in ["RE", "E", "hidden", "[REDACTED]token", "D]extra"] {
            scrubber.add_credential(&Secret::new(value));
        }
        let clean = scrubber.redact("hidden RE [REDACTED]token [REDACTED]extra");
        assert_eq!(clean, "[REDACTED] [REDACTED] [REDACTED] [REDACTED]");
        assert!(matches!(scrubber.redact(&clean), Cow::Borrowed(_)));
    }

    #[test]
    fn every_split_matches_the_complete_body_including_overlap_and_escaping() {
        let mut scrubber = Scrubber::default();
        for value in ["abc", "bcdefghijk", "é\u{1}", "RE", "D]suffix"] {
            scrubber.add_credential(&Secret::new(value));
        }
        let body = b"\xffabcdefghijkabc\xc3\xa9\x01 \xc3\xa9\\u0001 \xc3\xa9\\u{1} [REDACTED]suffix RE ab\xfe";
        let expected = scrubber.redact_bytes(body);
        assert_eq!(expected.as_ref(), b"\xff[REDACTED][REDACTED][REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED] ab\xfe");
        for split in 0..=body.len() {
            let mut stream = scrubber.clone().into_stream();
            let mut actual = Vec::new();
            let mut save = |bytes: &[u8]| actual.extend_from_slice(bytes);
            stream.push(&body[..split], &mut save);
            stream.push(&body[split..], &mut save);
            stream.finish(save);
            assert_eq!(actual.as_slice(), expected.as_ref(), "split at {split}");
        }
    }

    #[test]
    fn tiny_chunks_keep_their_boundaries_and_lookahead_is_bounded() {
        let mut scrubber = Scrubber::default();
        scrubber.add_credential(&Secret::new("RE"));
        scrubber.add("stream-token");
        let mut stream = scrubber.into_stream();
        let mut chunks = Vec::new();
        let mut save = |chunk: &[u8]| chunks.push(chunk.to_owned());
        let before = b"\xff[REDACTED]\xc3\xa9";
        let token = b"stream-token";
        for byte in before.iter().chain(token).chain(&[0xfe]) {
            stream.push(&[*byte], &mut save);
            stream.push(&[], &mut save);
            assert!(stream.pending.len() < token.len());
            assert!(stream.chunks.len() <= stream.pending.len());
        }
        assert_eq!(format!("{stream:?}"), "StreamScrubber { .. }");
        stream.finish(save);
        let mut expected: Vec<_> = before.iter().map(|&b| vec![b]).collect();
        expected.push(REDACTED.as_bytes().to_vec());
        expected.resize(before.len() + token.len(), Vec::new());
        expected.push(vec![0xfe]);
        assert!(
            chunks
                .into_iter()
                .eq(expected.into_iter().flat_map(|c| [c, vec![]]))
        );
    }
}
