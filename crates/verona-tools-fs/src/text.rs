//! Text decoding and encoding for the file tools.
//!
//! Owned by #63 (file access layer: encodings, binary detection, ignore
//! rules, read tracking).
//!
//! [`decode`] turns the bytes of a file into a `String` and a [`TextFormat`]
//! that remembers how to write the text back: the encoding, whether the file
//! starts with a byte order mark, and its line-ending style. Detection runs in
//! a fixed order:
//!
//! 1. A byte order mark for UTF-8, UTF-16LE or UTF-16BE.
//! 2. Content that looks binary is refused (see [`crate::detect`]).
//! 3. UTF-16 without a byte order mark, recognized by its pattern of zero
//!    bytes.
//! 4. Valid UTF-8.
//! 5. A statistical guess among legacy encodings, made by `chardetng`.
//!
//! Round trips are exact. When [`Decoded::lossy`] is false, encoding
//! [`Decoded::text`] with [`TextFormat::encode_verbatim`] reproduces the
//! original bytes, and so does [`TextFormat::encode`] when the file uses one
//! line-ending style throughout. Edits can match [`Decoded::normalized`]
//! text. Splice changes into [`Decoded::text`] and use
//! [`TextFormat::encode_verbatim`] to preserve untouched line endings.
//!
//! A tool that changes part of a file decodes it with [`decode_for_edit`]
//! and words an [`EncodeError`] with [`encode_refusal`], so the model gets
//! the same answer about a file from the edit tools and `apply_patch`
//! (#944).

use std::borrow::Cow;
use std::fmt;
use std::hash::{Hash, Hasher};

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{EncoderResult, Encoding, UTF_8, UTF_16BE, UTF_16LE};

use crate::detect::{self, BinaryInfo, Classification};

/// A character encoding that files can be decoded from and encoded to.
///
/// This wraps an [`encoding_rs::Encoding`]. Its [`name`](Self::name) is the
/// WHATWG name, such as `UTF-8`, `UTF-16LE` or `windows-1252`, and
/// [`for_label`](Self::for_label) turns a name or label back into an encoding.
#[derive(Clone, Copy)]
pub struct TextEncoding(&'static Encoding);

impl TextEncoding {
    /// UTF-8.
    pub const UTF_8: Self = Self(&encoding_rs::UTF_8_INIT);
    /// UTF-16, little-endian.
    pub const UTF_16LE: Self = Self(&encoding_rs::UTF_16LE_INIT);
    /// UTF-16, big-endian.
    pub const UTF_16BE: Self = Self(&encoding_rs::UTF_16BE_INIT);

    /// Wraps an `encoding_rs` encoding.
    #[must_use]
    pub const fn new(encoding: &'static Encoding) -> Self {
        Self(encoding)
    }

    /// Looks up an encoding by its name or any WHATWG label for it, ignoring
    /// case and surrounding whitespace.
    #[must_use]
    pub fn for_label(label: &str) -> Option<Self> {
        Encoding::for_label(label.as_bytes()).map(Self)
    }

    /// The WHATWG name of the encoding, such as `UTF-8` or `Shift_JIS`.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.0.name()
    }

    /// The underlying `encoding_rs` encoding.
    #[must_use]
    pub const fn encoding(self) -> &'static Encoding {
        self.0
    }

    /// Whether this is UTF-8.
    #[must_use]
    pub fn is_utf8(self) -> bool {
        self.0 == UTF_8
    }

    /// Whether this is UTF-16, in either byte order.
    #[must_use]
    pub fn is_utf16(self) -> bool {
        self.0 == UTF_16LE || self.0 == UTF_16BE
    }

    /// The byte order mark written before text in this encoding, or nothing
    /// for encodings that have none.
    #[must_use]
    pub fn bom(self) -> &'static [u8] {
        if self.0 == UTF_8 {
            b"\xEF\xBB\xBF"
        } else if self.0 == UTF_16LE {
            b"\xFF\xFE"
        } else if self.0 == UTF_16BE {
            b"\xFE\xFF"
        } else {
            b""
        }
    }
}

impl Default for TextEncoding {
    fn default() -> Self {
        Self::UTF_8
    }
}

impl PartialEq for TextEncoding {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for TextEncoding {}

impl Hash for TextEncoding {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

impl fmt::Debug for TextEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TextEncoding").field(&self.name()).finish()
    }
}

impl fmt::Display for TextEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A line-ending style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineEnding {
    /// `\n`, as on Unix.
    #[default]
    Lf,
    /// `\r\n`, as on Windows.
    CrLf,
    /// A lone `\r`, as on classic Mac OS.
    Cr,
}

impl LineEnding {
    /// The characters that end a line in this style.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }
}

/// How many lines of a text end in each line-ending style.
///
/// A final line with no line ending is not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LineEndingCounts {
    /// Lines ending in `\n` alone.
    pub lf: usize,
    /// Lines ending in `\r\n`.
    pub crlf: usize,
    /// Lines ending in `\r` alone.
    pub cr: usize,
}

impl LineEndingCounts {
    /// Counts the line endings in `text`.
    #[must_use]
    pub fn count(text: &str) -> Self {
        let mut counts = Self::default();
        let mut bytes = text.bytes().peekable();
        while let Some(byte) = bytes.next() {
            match byte {
                b'\n' => counts.lf += 1,
                b'\r' if bytes.peek() == Some(&b'\n') => {
                    bytes.next();
                    counts.crlf += 1;
                }
                b'\r' => counts.cr += 1,
                _ => {}
            }
        }
        counts
    }

    /// The number of line endings of every style.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.lf + self.crlf + self.cr
    }

    /// The most common style, or `None` when the text has no line endings.
    ///
    /// Ties go to `\n`, then `\r\n`, then `\r`.
    #[must_use]
    pub fn dominant(&self) -> Option<LineEnding> {
        if self.total() == 0 {
            return None;
        }
        let mut best = (LineEnding::Lf, self.lf);
        for candidate in [(LineEnding::CrLf, self.crlf), (LineEnding::Cr, self.cr)] {
            if candidate.1 > best.1 {
                best = candidate;
            }
        }
        Some(best.0)
    }

    /// Whether the text uses more than one line-ending style.
    #[must_use]
    pub const fn is_mixed(&self) -> bool {
        let styles = (self.lf > 0) as u8 + (self.crlf > 0) as u8 + (self.cr > 0) as u8;
        styles > 1
    }

    /// Whether every line ending in the text, if any, is `ending`.
    #[must_use]
    pub const fn all_are(&self, ending: LineEnding) -> bool {
        match ending {
            LineEnding::Lf => self.crlf == 0 && self.cr == 0,
            LineEnding::CrLf => self.lf == 0 && self.cr == 0,
            LineEnding::Cr => self.lf == 0 && self.crlf == 0,
        }
    }
}

/// Rewrites every line ending in `text` (`\r\n`, `\n` or a lone `\r`) as
/// `\n`. Borrows when there is nothing to change.
#[must_use]
pub fn normalize_line_endings(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Rewrites every line ending in `text` (`\r\n`, `\n` or a lone `\r`) in the
/// `ending` style. Borrows when there is nothing to change.
#[must_use]
pub fn convert_line_endings(text: &str, ending: LineEnding) -> Cow<'_, str> {
    if LineEndingCounts::count(text).all_are(ending) {
        return Cow::Borrowed(text);
    }
    let normalized = normalize_line_endings(text);
    match ending {
        LineEnding::Lf => normalized,
        LineEnding::CrLf | LineEnding::Cr => Cow::Owned(normalized.replace('\n', ending.as_str())),
    }
}

/// How a text file is stored on disk: what is needed to write text back in
/// the same form it was read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextFormat {
    /// The character encoding.
    pub encoding: TextEncoding,
    /// Whether the file starts with a byte order mark. Only UTF-8 and UTF-16
    /// have one; this is ignored for other encodings.
    pub bom: bool,
    /// The line-ending style that [`TextFormat::encode`] writes. For a file
    /// with mixed line endings this is the most common style.
    pub line_ending: LineEnding,
}

impl TextFormat {
    /// Encodes `text` in this format, first rewriting every line ending in it
    /// (`\r\n`, `\n` or a lone `\r`) as [`line_ending`](Self::line_ending).
    ///
    /// Use this for a whole-file replacement that should have a single
    /// line-ending style. For edits that retain untouched lines, use
    /// [`encode_verbatim`](Self::encode_verbatim).
    ///
    /// # Errors
    ///
    /// Fails when the text contains a character the encoding cannot
    /// represent, or when the encoding cannot be written.
    pub fn encode(&self, text: &str) -> Result<Vec<u8>, EncodeError> {
        self.encode_verbatim(&convert_line_endings(text, self.line_ending))
    }

    /// Encodes `text` in this format exactly as given, leaving its line
    /// endings alone.
    ///
    /// # Errors
    ///
    /// Fails when the text contains a character the encoding cannot
    /// represent, or when the encoding cannot be written.
    pub fn encode_verbatim(&self, text: &str) -> Result<Vec<u8>, EncodeError> {
        let encoding = self.encoding;
        let mut out = Vec::with_capacity(text.len() + 3);
        if self.bom {
            out.extend_from_slice(encoding.bom());
        }
        let raw = encoding.encoding();
        if raw == UTF_8 {
            out.extend_from_slice(text.as_bytes());
        } else if raw == UTF_16LE {
            out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        } else if raw == UTF_16BE {
            out.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        } else if raw.output_encoding() == raw {
            encode_legacy(encoding, text, &mut out)?;
        } else {
            return Err(EncodeError::Unsupported { encoding });
        }
        Ok(out)
    }
}

/// Encodes `text` with a single-byte or legacy multi-byte encoding, failing
/// on the first character it cannot represent.
fn encode_legacy(
    encoding: TextEncoding,
    mut text: &str,
    out: &mut Vec<u8>,
) -> Result<(), EncodeError> {
    let mut encoder = encoding.encoding().new_encoder();
    loop {
        let room = encoder
            .max_buffer_length_from_utf8_without_replacement(text.len())
            .unwrap_or(text.len())
            .max(16);
        let start = out.len();
        out.resize(start + room, 0);
        let (result, read, written) =
            encoder.encode_from_utf8_without_replacement(text, &mut out[start..], true);
        out.truncate(start + written);
        text = &text[read..];
        match result {
            EncoderResult::InputEmpty => return Ok(()),
            EncoderResult::OutputFull => {}
            EncoderResult::Unmappable(character) => {
                return Err(EncodeError::Unrepresentable {
                    encoding,
                    character,
                });
            }
        }
    }
}

/// Why text could not be encoded.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    /// The text contains a character the encoding has no bytes for.
    #[error("the text contains {character:?}, which {encoding} cannot represent")]
    Unrepresentable {
        /// The file's encoding.
        encoding: TextEncoding,
        /// The first character that could not be encoded.
        character: char,
    },
    /// The encoding is one that can be read but not written.
    #[error("writing text as {encoding} is not supported")]
    Unsupported {
        /// The file's encoding.
        encoding: TextEncoding,
    },
}

/// The message for a change that was not made because the file's encoding
/// cannot hold the new text. `shown` is the file's path as the tool shows it
/// to the model.
#[must_use]
pub fn encode_refusal(shown: &str, error: &EncodeError) -> String {
    format!(
        "{shown} was not changed: {error}. The file keeps its encoding when it is written, so use only characters that encoding has."
    )
}

/// A decoded text file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// The text, with its line endings exactly as they are in the file.
    pub text: String,
    /// How to write the text back.
    pub format: TextFormat,
    /// The line endings found in the text.
    pub line_endings: LineEndingCounts,
    /// Whether writing the text back would not reproduce the file: some
    /// bytes were malformed in the detected encoding and were replaced with
    /// U+FFFD, or the file uses a byte sequence the encoder never writes,
    /// such as a duplicate `Shift_JIS` code. [`decode_for_edit`] refuses a
    /// lossy text, since writing it would change bytes nobody edited.
    pub lossy: bool,
}

impl Decoded {
    /// The text with every line ending rewritten as `\n`.
    #[must_use]
    pub fn normalized(&self) -> Cow<'_, str> {
        normalize_line_endings(&self.text)
    }

    /// Whether the text uses more than one line-ending style.
    #[must_use]
    pub const fn has_mixed_line_endings(&self) -> bool {
        self.line_endings.is_mixed()
    }
}

/// Why a file could not be decoded as text.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// The content looks binary.
    #[error("the file is binary ({0})")]
    Binary(BinaryInfo),
    /// The content is text in an encoding that cannot be decoded, such as
    /// UTF-32.
    #[error("the file is encoded as {0}, which is not supported")]
    UnsupportedEncoding(&'static str),
}

/// Decodes the bytes of a file as text, detecting its encoding and
/// line-ending style. See the [module documentation](self) for the order in
/// which encodings are tried.
///
/// # Errors
///
/// Fails when the content looks binary (judged from its first
/// [`SNIFF_LEN`](crate::detect::SNIFF_LEN) bytes) or is in an unsupported
/// encoding.
pub fn decode(bytes: &[u8]) -> Result<Decoded, DecodeError> {
    let (encoding, bom_len) = input_encoding(bytes)?;
    Ok(decode_as(encoding, bytes, bom_len))
}

/// Why a file cannot be edited as text, from [`decode_for_edit`].
///
/// Each message is the whole answer the model gets. `shown` is the file's
/// path as the tool shows it to the model.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotEditable {
    /// The content looks binary.
    #[error("{shown} is a binary file ({info}), so it cannot be edited as text.")]
    Binary {
        /// The file.
        shown: String,
        /// What the content looks like.
        info: BinaryInfo,
    },
    /// The content is text in an encoding that cannot be decoded.
    #[error("{shown} is encoded as {encoding}, which the edit tools cannot write.")]
    UnsupportedEncoding {
        /// The file.
        shown: String,
        /// The name of the encoding.
        encoding: &'static str,
    },
    /// Writing the decoded text back would not reproduce the file, as
    /// [`Decoded::lossy`] explains.
    #[error(
        "{shown} has bytes that are not valid {encoding}, and editing it as text would change them. Change it another way, such as with a shell command."
    )]
    Lossy {
        /// The file.
        shown: String,
        /// The encoding the file was decoded from.
        encoding: TextEncoding,
    },
}

/// Decodes a file in order to change part of it, as [`decode`] does, and
/// refuses a [lossy](Decoded::lossy) result. `shown` is the file's path as
/// the tool shows it to the model.
///
/// # Errors
///
/// Fails when [`decode`] does, or when writing the text back would change
/// bytes nobody edited.
pub fn decode_for_edit(shown: &str, bytes: &[u8]) -> Result<Decoded, NotEditable> {
    let decoded = decode(bytes).map_err(|error| match error {
        DecodeError::Binary(info) => NotEditable::Binary {
            shown: shown.to_owned(),
            info,
        },
        DecodeError::UnsupportedEncoding(encoding) => NotEditable::UnsupportedEncoding {
            shown: shown.to_owned(),
            encoding,
        },
    })?;
    if decoded.lossy {
        return Err(NotEditable::Lossy {
            shown: shown.to_owned(),
            encoding: decoded.format.encoding,
        });
    }
    Ok(decoded)
}

/// Decode a prefix of a longer text file. Incomplete trailing bytes stay in
/// the decoder, including a partial UTF-16 code unit or high surrogate. A
/// byte order mark split by the read limit yields an empty preview.
///
/// # Errors
///
/// Returns the same errors as [`decode`] for unsupported or binary content.
pub fn decode_prefix(bytes: &[u8]) -> Result<String, DecodeError> {
    if [b"\xEF\xBB\xBF".as_slice(), b"\xFF\xFE", b"\xFE\xFF"]
        .iter()
        .any(|bom| bytes.len() < bom.len() && bom.starts_with(bytes))
    {
        return Ok(String::new());
    }
    if let Err(error) = std::str::from_utf8(bytes)
        && error.error_len().is_none()
        && !bytes[..error.valid_up_to()].contains(&0)
    {
        // This prefix is valid UTF-8 through the final partial character.
        // Do not let a charset guesser treat the fragment as a legacy byte.
        return decode(&bytes[..error.valid_up_to()]).map(|text| text.text);
    }
    let (encoding, bom_len) = input_encoding(bytes)?;
    let mut remaining = &bytes[bom_len..];
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut text = String::new();
    loop {
        text.reserve(remaining.len().clamp(32, 8192));
        let (status, read, _) = decoder.decode_to_string(remaining, &mut text, false);
        if status == encoding_rs::CoderResult::InputEmpty {
            break;
        }
        remaining = &remaining[read..];
    }
    Ok(text)
}

fn input_encoding(bytes: &[u8]) -> Result<(&'static Encoding, usize), DecodeError> {
    if let Some(name) = utf32_bom(bytes) {
        return Err(DecodeError::UnsupportedEncoding(name));
    }
    let detected = if let Some(found) = Encoding::for_bom(bytes) {
        found
    } else {
        if let Classification::Binary(info) = detect::classify(bytes) {
            return Err(DecodeError::Binary(info));
        }
        (guess_encoding(bytes), 0)
    };
    Ok(detected)
}

/// Decodes `bytes` in `encoding`, skipping a byte order mark of `bom_len`
/// bytes.
fn decode_as(encoding: &'static Encoding, bytes: &[u8], bom_len: usize) -> Decoded {
    let body = &bytes[bom_len..];
    let (text, malformed) = encoding.decode_without_bom_handling(body);
    let text = text.into_owned();
    let line_endings = LineEndingCounts::count(&text);
    let format = TextFormat {
        encoding: TextEncoding(encoding),
        bom: bom_len > 0,
        line_ending: line_endings.dominant().unwrap_or_default(),
    };
    // Well-formed UTF-8 and UTF-16 always encode back to the same bytes.
    // Some legacy encodings have several byte sequences for one character,
    // such as the duplicate NEC and IBM rows of Shift_JIS, and encoding
    // writes only the canonical one, so check that the text comes back.
    let lossy = malformed
        || (!format.encoding.is_utf8()
            && !format.encoding.is_utf16()
            && format
                .encode_verbatim(&text)
                .map_or(true, |encoded| encoded != bytes));
    Decoded {
        text,
        format,
        line_endings,
        lossy,
    }
}

/// Picks the encoding of content that has no byte order mark.
fn guess_encoding(bytes: &[u8]) -> &'static Encoding {
    if let Some(encoding) = sniff_utf16(detect::sample(bytes)) {
        return encoding;
    }
    // `chardetng` rules UTF-8 out at the first malformed byte, which would
    // turn a UTF-8 file with one stray byte into mojibake. Content with more
    // well-formed non-ASCII characters than malformed sequences is decoded as
    // UTF-8 instead, replacing the malformed bytes.
    let (non_ascii, malformed) = utf8_profile(bytes);
    if malformed == 0 || non_ascii > malformed {
        return UTF_8;
    }
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(bytes, true);
    detector.guess(None, Utf8Detection::Allow)
}

/// Reads `bytes` as UTF-8 and counts the well-formed non-ASCII characters
/// and the malformed sequences.
fn utf8_profile(mut bytes: &[u8]) -> (usize, usize) {
    let lead_bytes = |valid: &[u8]| valid.iter().filter(|&&byte| byte >= 0xC0).count();
    let (mut non_ascii, mut malformed) = (0, 0);
    loop {
        match std::str::from_utf8(bytes) {
            Ok(_) => return (non_ascii + lead_bytes(bytes), malformed),
            Err(error) => {
                let (valid, rest) = bytes.split_at(error.valid_up_to());
                non_ascii += lead_bytes(valid);
                malformed += 1;
                match error.error_len() {
                    Some(len) => bytes = &rest[len..],
                    None => return (non_ascii, malformed),
                }
            }
        }
    }
}

/// Returns the name of a UTF-32 encoding when `bytes` starts with its byte
/// order mark. `encoding_rs` cannot decode UTF-32.
fn utf32_bom(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\xFF\xFE\x00\x00") {
        Some("UTF-32LE")
    } else if bytes.starts_with(b"\x00\x00\xFE\xFF") {
        Some("UTF-32BE")
    } else {
        None
    }
}

/// Recognizes UTF-16 without a byte order mark from a sample of content.
///
/// Mostly-ASCII UTF-16 has a zero in one byte of each code unit. This
/// accepts the sample when at least half of its code units are a printable
/// ASCII character or whitespace in one byte order, none are in the other
/// byte order, and none are U+0000. Text in UTF-16 with little ASCII is not recognized and falls
/// through to the legacy-encoding guess.
pub(crate) fn sniff_utf16(sample: &[u8]) -> Option<&'static Encoding> {
    let units = sample.len() / 2;
    if units < 2 {
        return None;
    }
    let ascii =
        |low: u8, high: u8| high == 0 && (low.is_ascii_graphic() || b" \t\n\r\x0C".contains(&low));
    let (mut little, mut big) = (0usize, 0usize);
    for &[first, second] in sample.as_chunks::<2>().0 {
        // U+0000 is rare in text, and common in UTF-32 and binary data.
        if first == 0 && second == 0 {
            return None;
        }
        if ascii(first, second) {
            little += 1;
        } else if ascii(second, first) {
            big += 1;
        }
    }
    if little * 2 >= units && big == 0 {
        Some(UTF_16LE)
    } else if big * 2 >= units && little == 0 {
        Some(UTF_16BE)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::BinaryCategory;
    use verona_types::MediaType;

    /// Decodes `bytes`, checks the format, and checks that both encoders
    /// reproduce the bytes.
    fn round_trip(bytes: &[u8], encoding: TextEncoding, bom: bool, ending: LineEnding) -> Decoded {
        let decoded = decode(bytes).expect("decodes");
        assert!(!decoded.lossy, "decoding was lossy");
        assert_eq!(decoded.format.encoding, encoding);
        assert_eq!(decoded.format.bom, bom);
        assert_eq!(decoded.format.line_ending, ending);
        assert_eq!(
            decoded
                .format
                .encode_verbatim(&decoded.text)
                .expect("encodes"),
            bytes
        );
        assert_eq!(
            decoded.format.encode(&decoded.text).expect("encodes"),
            bytes
        );
        decoded
    }

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn utf16be(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_be_bytes).collect()
    }

    #[test]
    fn plain_utf8_round_trips() {
        let decoded = round_trip(
            "fn main() {}\n// naïve café\n".as_bytes(),
            TextEncoding::UTF_8,
            false,
            LineEnding::Lf,
        );
        assert_eq!(decoded.text, "fn main() {}\n// naïve café\n");
    }

    #[test]
    fn empty_file_is_utf8_text() {
        let decoded = round_trip(b"", TextEncoding::UTF_8, false, LineEnding::Lf);
        assert_eq!(decoded.text, "");
        assert_eq!(decoded.line_endings.total(), 0);
    }

    #[test]
    fn crlf_round_trips() {
        let bytes = b"one\r\ntwo\r\nthree\r\n";
        let decoded = round_trip(bytes, TextEncoding::UTF_8, false, LineEnding::CrLf);
        assert_eq!(decoded.line_endings.crlf, 3);
        assert_eq!(decoded.normalized(), "one\ntwo\nthree\n");
    }

    #[test]
    fn crlf_is_restored_after_editing_normalized_text() {
        let decoded = decode(b"one\r\ntwo\r\n").expect("decodes");
        let edited = decoded.normalized().replace("two", "2\nthree");
        assert_eq!(
            decoded.format.encode(&edited).expect("encodes"),
            b"one\r\n2\r\nthree\r\n"
        );
    }

    #[test]
    fn cr_round_trips() {
        round_trip(b"one\rtwo\r", TextEncoding::UTF_8, false, LineEnding::Cr);
    }

    #[test]
    fn utf8_bom_round_trips() {
        let bytes = b"\xEF\xBB\xBFname,value\r\nx,1\r\n";
        let decoded = round_trip(bytes, TextEncoding::UTF_8, true, LineEnding::CrLf);
        assert_eq!(decoded.text, "name,value\r\nx,1\r\n");
    }

    #[test]
    fn utf16le_with_bom_round_trips() {
        let mut bytes = b"\xFF\xFE".to_vec();
        bytes.extend(utf16le("héllo\r\nwörld 日本\r\n"));
        let decoded = round_trip(&bytes, TextEncoding::UTF_16LE, true, LineEnding::CrLf);
        assert_eq!(decoded.text, "héllo\r\nwörld 日本\r\n");
    }

    #[test]
    fn utf16be_with_bom_round_trips() {
        let mut bytes = b"\xFE\xFF".to_vec();
        bytes.extend(utf16be("héllo\nwörld\n"));
        let decoded = round_trip(&bytes, TextEncoding::UTF_16BE, true, LineEnding::Lf);
        assert_eq!(decoded.text, "héllo\nwörld\n");
    }

    #[test]
    fn utf16_without_bom_is_recognized() {
        let text = "[settings]\r\nname = value\r\n";
        let decoded = round_trip(
            &utf16le(text),
            TextEncoding::UTF_16LE,
            false,
            LineEnding::CrLf,
        );
        assert_eq!(decoded.text, text);
        let decoded = round_trip(
            &utf16be(text),
            TextEncoding::UTF_16BE,
            false,
            LineEnding::CrLf,
        );
        assert_eq!(decoded.text, text);
    }

    #[test]
    fn utf16_edit_keeps_bom_and_crlf() {
        let mut bytes = b"\xFF\xFE".to_vec();
        bytes.extend(utf16le("a\r\nb\r\n"));
        let decoded = decode(&bytes).expect("decodes");
        let edited = decoded.normalized().replace('b', "β");
        let mut expected = b"\xFF\xFE".to_vec();
        expected.extend(utf16le("a\r\nβ\r\n"));
        assert_eq!(decoded.format.encode(&edited).expect("encodes"), expected);
    }

    #[test]
    fn legacy_encoding_is_detected_and_round_trips() {
        let (bytes, _, _) = encoding_rs::WINDOWS_1252
            .encode("Déjà vu: the café served crème brûlée to a naïve fiancée.\n");
        let decoded = decode(&bytes).expect("decodes");
        assert!(!decoded.lossy);
        assert_eq!(decoded.format.encoding.name(), "windows-1252");
        assert!(decoded.text.contains("crème brûlée"));
        assert_eq!(
            decoded.format.encode(&decoded.text).expect("encodes"),
            bytes.as_ref()
        );
    }

    #[test]
    fn legacy_encoding_rejects_unrepresentable_text() {
        let format = TextFormat {
            encoding: TextEncoding::for_label("windows-1252").expect("known label"),
            ..TextFormat::default()
        };
        assert_eq!(format.encode("résumé").expect("encodes"), b"r\xE9sum\xE9");
        assert_eq!(
            format.encode("日本"),
            Err(EncodeError::Unrepresentable {
                encoding: format.encoding,
                character: '日',
            })
        );
    }

    #[test]
    fn malformed_utf8_is_lossy() {
        // Mostly UTF-8 with one stray continuation byte.
        let mut bytes = "naïve café résumé, déjà vu, coöperate, smörgåsbord\n"
            .repeat(4)
            .into_bytes();
        bytes.push(0x80);
        let decoded = decode(&bytes).expect("decodes");
        assert_eq!(decoded.format.encoding, TextEncoding::UTF_8);
        assert!(decoded.lossy);
    }

    #[test]
    fn noncanonical_legacy_bytes_are_lossy() {
        let shift_jis = encoding_rs::SHIFT_JIS;
        let (canonical, _, _) = shift_jis.encode("約≒十\n");
        assert!(!decode_as(shift_jis, &canonical, 0).lossy);
        // 87 90 is a duplicate code for the same character, U+2252, which
        // the encoder writes as 81 E0.
        let mut duplicate = canonical.into_owned();
        let at = duplicate
            .windows(2)
            .position(|pair| pair == b"\x81\xE0")
            .expect("canonical bytes for U+2252");
        duplicate[at..at + 2].copy_from_slice(b"\x87\x90");
        let decoded = decode_as(shift_jis, &duplicate, 0);
        assert_eq!(decoded.text, "約≒十\n");
        assert!(decoded.lossy);
    }

    #[test]
    fn mixed_line_endings_round_trip_verbatim() {
        let bytes = b"a\r\nb\nc\r\nd\r\n";
        let decoded = decode(bytes).expect("decodes");
        assert!(decoded.has_mixed_line_endings());
        assert_eq!(decoded.format.line_ending, LineEnding::CrLf);
        assert_eq!(
            decoded
                .format
                .encode_verbatim(&decoded.text)
                .expect("encodes"),
            bytes
        );
        // `encode` settles on the dominant style.
        assert_eq!(
            decoded.format.encode(&decoded.text).expect("encodes"),
            b"a\r\nb\r\nc\r\nd\r\n"
        );
    }

    #[test]
    fn binary_content_is_refused() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01";
        match decode(png) {
            Err(DecodeError::Binary(info)) => {
                assert_eq!(info.category, BinaryCategory::Image);
                assert_eq!(info.mime_type, Some(MediaType::IMAGE_PNG));
            }
            other => panic!("expected a binary error, got {other:?}"),
        }
    }

    #[test]
    fn utf32_is_unsupported() {
        assert_eq!(
            decode(b"\xFF\xFE\x00\x00a\x00\x00\x00"),
            Err(DecodeError::UnsupportedEncoding("UTF-32LE"))
        );
    }

    #[test]
    fn decode_for_edit_accepts_what_can_be_written_back() {
        let bytes = b"\xFF\xFEa\x00\r\x00\n\x00";
        assert_eq!(
            decode_for_edit("notes.txt", bytes),
            Ok(decode(bytes).expect("decodes"))
        );
    }

    #[test]
    fn decode_for_edit_words_each_refusal() {
        let refusal = |shown: &str, bytes: &[u8]| {
            decode_for_edit(shown, bytes)
                .expect_err("the file is refused")
                .to_string()
        };
        assert_eq!(
            refusal(
                "image.png",
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01"
            ),
            "image.png is a binary file (image/png), so it cannot be edited as text."
        );
        assert_eq!(
            refusal("wide.txt", b"\xFF\xFE\x00\x00a\x00\x00\x00"),
            "wide.txt is encoded as UTF-32LE, which the edit tools cannot write."
        );
        let mut lossy = "naïve café résumé, déjà vu, coöperate, smörgåsbord\n"
            .repeat(4)
            .into_bytes();
        lossy.push(0x80);
        assert_eq!(
            refusal("docs/lossy.txt", &lossy),
            "docs/lossy.txt has bytes that are not valid UTF-8, and editing it as text would change them. Change it another way, such as with a shell command."
        );
    }

    #[test]
    fn encode_refusal_names_the_file_and_the_reason() {
        let format = TextFormat {
            encoding: TextEncoding::for_label("windows-1252").expect("known label"),
            ..TextFormat::default()
        };
        let error = format.encode("日本").expect_err("not in windows-1252");
        assert_eq!(
            encode_refusal("menu.txt", &error),
            "menu.txt was not changed: the text contains '日', which windows-1252 cannot represent. The file keeps its encoding when it is written, so use only characters that encoding has."
        );
    }

    #[test]
    fn line_ending_counts() {
        let counts = LineEndingCounts::count("a\nb\r\nc\rd\r\n\r");
        assert_eq!(
            counts,
            LineEndingCounts {
                lf: 1,
                crlf: 2,
                cr: 2
            }
        );
        assert!(counts.is_mixed());
        // Ties go to LF, then CRLF.
        assert_eq!(counts.dominant(), Some(LineEnding::CrLf));
        assert_eq!(
            LineEndingCounts::count("a\nb\r\n").dominant(),
            Some(LineEnding::Lf)
        );
        assert_eq!(LineEndingCounts::count("no newline").dominant(), None);
    }

    #[test]
    fn line_ending_conversion() {
        assert_eq!(normalize_line_endings("a\r\nb\rc\n"), "a\nb\nc\n");
        assert!(matches!(normalize_line_endings("a\nb\n"), Cow::Borrowed(_)));
        assert_eq!(
            convert_line_endings("a\nb\r\nc\r", LineEnding::CrLf),
            "a\r\nb\r\nc\r\n"
        );
        assert!(matches!(
            convert_line_endings("a\r\nb", LineEnding::CrLf),
            Cow::Borrowed(_)
        ));
        assert_eq!(convert_line_endings("a\r\nb\n", LineEnding::Cr), "a\rb\r");
    }

    #[test]
    fn encoding_labels() {
        assert_eq!(TextEncoding::for_label("utf8"), Some(TextEncoding::UTF_8));
        assert_eq!(
            TextEncoding::for_label(" Latin1 ").map(TextEncoding::name),
            Some("windows-1252")
        );
        assert_eq!(TextEncoding::for_label("no such encoding"), None);
        assert_eq!(TextEncoding::UTF_16BE.to_string(), "UTF-16BE");
        assert!(TextEncoding::UTF_16LE.is_utf16());
        assert!(!TextEncoding::UTF_8.is_utf16());
    }
}
