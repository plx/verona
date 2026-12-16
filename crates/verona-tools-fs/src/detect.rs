//! Binary detection and file-size limits for the file tools.
//!
//! Owned by #63 (file access layer: encodings, binary detection, ignore
//! rules, read tracking).
//!
//! [`classify`] decides from the first [`SNIFF_LEN`] bytes of a file whether
//! it is text, the way Git does. Content is binary when it has a zero byte
//! (unless it is UTF-16), a high share of control characters, or a PDF
//! header. Binary content is then identified by its magic number with
//! `infer`, so tools can say what a file is ("a PNG image") rather than only
//! that it is not text.
//!
//! [`FileLimits`] caps how large a file the tools will read whole.

use std::fmt;

use encoding_rs::Encoding;
use infer::MatcherType;
use verona_types::MediaType;

use crate::text;

/// How many leading bytes [`classify`] looks at.
pub const SNIFF_LEN: usize = 8 * 1024;

/// The leading bytes of `bytes` that [`classify`] looks at.
#[must_use]
pub fn sample(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(SNIFF_LEN)]
}

/// Whether content is text or binary.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Classification {
    /// The content looks like text in some encoding.
    Text,
    /// The content looks binary.
    Binary(BinaryInfo),
}

impl Classification {
    /// Whether the content looks binary.
    #[must_use]
    pub const fn is_binary(&self) -> bool {
        matches!(self, Self::Binary(_))
    }
}

/// What kind of binary content a file holds, as far as its magic number
/// tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BinaryCategory {
    /// An image, such as PNG, JPEG or GIF.
    Image,
    /// A PDF document.
    Pdf,
    /// An archive or compressed file, such as zip or gzip.
    Archive,
    /// Audio.
    Audio,
    /// Video.
    Video,
    /// A font.
    Font,
    /// An office document or e-book, such as DOCX or EPUB.
    Document,
    /// An executable, library or other application file.
    Application,
    /// Binary content of no recognized type.
    Other,
}

/// A description of binary content.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BinaryInfo {
    /// The broad kind of content.
    pub category: BinaryCategory,
    /// The MIME type, when the content was recognized.
    pub mime_type: Option<MediaType>,
    /// The usual file extension for the content, without a dot, when it was
    /// recognized.
    pub extension: Option<&'static str>,
}

impl BinaryInfo {
    /// Binary content of no recognized type.
    pub const UNKNOWN: Self = Self {
        category: BinaryCategory::Other,
        mime_type: None,
        extension: None,
    };

    /// Identifies binary content from the magic number at its start.
    #[must_use]
    pub fn identify(bytes: &[u8]) -> Self {
        let Some(kind) = infer::get(sample(bytes)) else {
            return Self::UNKNOWN;
        };
        // `infer` names only well-formed types. Should one fail the check,
        // the content is described without a type.
        let mime_type = MediaType::new(kind.mime_type()).ok();
        let category = match kind.matcher_type() {
            _ if mime_type
                .as_ref()
                .is_some_and(|mime_type| mime_type.is(&MediaType::APPLICATION_PDF)) =>
            {
                BinaryCategory::Pdf
            }
            MatcherType::Image => BinaryCategory::Image,
            MatcherType::Archive => BinaryCategory::Archive,
            MatcherType::Audio => BinaryCategory::Audio,
            MatcherType::Video => BinaryCategory::Video,
            MatcherType::Font => BinaryCategory::Font,
            MatcherType::Doc | MatcherType::Book => BinaryCategory::Document,
            MatcherType::App => BinaryCategory::Application,
            MatcherType::Custom => BinaryCategory::Other,
            // A text type (HTML, XML, a shell script) matched content that is
            // not text, so the match says nothing useful.
            MatcherType::Text => return Self::UNKNOWN,
        };
        Self {
            category,
            mime_type,
            extension: Some(kind.extension()),
        }
    }
}

impl fmt::Display for BinaryInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.mime_type {
            Some(mime_type) => f.write_str(mime_type.as_str()),
            None => f.write_str("unrecognized binary data"),
        }
    }
}

/// Decides whether content is text or binary from its first [`SNIFF_LEN`]
/// bytes.
///
/// Content is text when it starts with a UTF-8 or UTF-16 byte order mark,
/// and binary when it starts with a UTF-32 one. Otherwise it is binary when it starts with a PDF header, contains a zero
/// byte and does not look like UTF-16, or when more than one byte in eight is
/// a control character other than whitespace and escape. Anything else is
/// text, in UTF-8 or a legacy encoding.
#[must_use]
pub fn classify(bytes: &[u8]) -> Classification {
    let sample = sample(bytes);
    // UTF-32 cannot be decoded. Its little-endian byte order mark starts
    // with the UTF-16LE one, so check for it first.
    if sample.starts_with(b"\xFF\xFE\x00\x00") || sample.starts_with(b"\x00\x00\xFE\xFF") {
        return Classification::Binary(BinaryInfo::UNKNOWN);
    }
    if Encoding::for_bom(sample).is_some() {
        return Classification::Text;
    }
    if sample.starts_with(b"%PDF-") {
        return Classification::Binary(BinaryInfo::identify(sample));
    }
    if sample.contains(&0) {
        if text::sniff_utf16(sample).is_some() {
            return Classification::Text;
        }
        return Classification::Binary(BinaryInfo::identify(sample));
    }
    let controls = sample
        .iter()
        .filter(|&&byte| is_binary_control(byte))
        .count();
    if controls * 8 > sample.len() {
        return Classification::Binary(BinaryInfo::identify(sample));
    }
    Classification::Text
}

/// Whether content looks binary. Shorthand for [`classify`].
#[must_use]
pub fn is_binary(bytes: &[u8]) -> bool {
    classify(bytes).is_binary()
}

/// Control characters that text rarely contains: everything below space
/// except tab, line feed, vertical tab, form feed, carriage return and
/// escape, plus delete.
const fn is_binary_control(byte: u8) -> bool {
    matches!(byte, 0x00..=0x08 | 0x0E..=0x1A | 0x1C..=0x1F | 0x7F)
}

/// The default for [`FileLimits::max_text_bytes`]: 16 MiB.
pub const DEFAULT_MAX_TEXT_BYTES: u64 = 16 * 1024 * 1024;

/// Size limits for reading files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileLimits {
    /// The largest file, in bytes, that tools load into memory and decode
    /// whole. Larger files need a ranged read or a search instead.
    pub max_text_bytes: u64,
}

impl Default for FileLimits {
    fn default() -> Self {
        Self {
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
        }
    }
}

impl FileLimits {
    /// Checks that a file of `len` bytes is small enough to read whole.
    ///
    /// # Errors
    ///
    /// Fails when `len` is over [`max_text_bytes`](Self::max_text_bytes).
    pub const fn check(&self, len: u64) -> Result<(), FileTooLarge> {
        if len > self.max_text_bytes {
            Err(FileTooLarge {
                len,
                limit: self.max_text_bytes,
            })
        } else {
            Ok(())
        }
    }
}

/// A file is over the size limit for reading it whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error(
    "the file is {}, over the {} limit for reading a file whole",
    ByteSize(*len),
    ByteSize(*limit)
)]
pub struct FileTooLarge {
    /// The size of the file, in bytes.
    pub len: u64,
    /// The limit it is over, in bytes.
    pub limit: u64,
}

/// Formats a byte count for people: `512 bytes`, `1.5 KiB`, `16.0 MiB`.
struct ByteSize(u64);

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
        let bytes = self.0;
        if bytes < 1024 {
            return write!(f, "{bytes} bytes");
        }
        let mut unit = 1024u64;
        let mut index = 0;
        while index + 1 < UNITS.len() && bytes / unit >= 1024 {
            unit *= 1024;
            index += 1;
        }
        let tenths = u128::from(bytes) * 10 / u128::from(unit);
        write!(f, "{}.{} {}", tenths / 10, tenths % 10, UNITS[index])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_text() {
        assert_eq!(classify(b""), Classification::Text);
        assert_eq!(classify(b"plain ascii\n"), Classification::Text);
        assert_eq!(classify("ünïcödé ✓\n".as_bytes()), Classification::Text);
        // Escape sequences, tabs and form feeds are fine.
        assert_eq!(
            classify(b"\x1b[31mred\x1b[0m\tcol\x0c\n"),
            Classification::Text
        );
        // Latin-1 text is not binary.
        assert_eq!(classify(b"r\xE9sum\xE9 na\xEFve\n"), Classification::Text);
    }

    #[test]
    fn utf16_is_text() {
        let utf16le: Vec<u8> = "hello\nworld\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(classify(&utf16le), Classification::Text);
        let mut with_bom = b"\xFE\xFF".to_vec();
        with_bom.extend("hi".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(classify(&with_bom), Classification::Text);
    }

    #[test]
    fn zero_bytes_are_binary() {
        let classification = classify(b"looks like text\x00but is not");
        assert_eq!(classification, Classification::Binary(BinaryInfo::UNKNOWN));
        assert!(is_binary(b"\x00\x01\x02\x03"));
    }

    #[test]
    fn control_characters_are_binary() {
        let mut bytes = b"abcdefgh".repeat(5);
        bytes.extend([
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0E, 0x0F, 0x10,
        ]);
        assert!(is_binary(&bytes));
        // A few stray control characters do not make text binary.
        let mut bytes = b"abcdefgh".repeat(10);
        bytes.push(0x07);
        assert!(!is_binary(&bytes));
    }

    #[test]
    fn known_formats_are_identified() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR";
        assert_eq!(
            classify(png),
            Classification::Binary(BinaryInfo {
                category: BinaryCategory::Image,
                mime_type: Some(MediaType::IMAGE_PNG),
                extension: Some("png"),
            })
        );
        let gzip = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03";
        let Classification::Binary(info) = classify(gzip) else {
            panic!("gzip should be binary");
        };
        assert_eq!(info.category, BinaryCategory::Archive);
        assert_eq!(info.to_string(), "application/gzip");
    }

    #[test]
    fn pdf_is_binary_even_when_ascii() {
        let Classification::Binary(info) = classify(b"%PDF-1.4\n1 0 obj\n<< >>\nendobj\n") else {
            panic!("a PDF should be binary");
        };
        assert_eq!(info.category, BinaryCategory::Pdf);
        assert_eq!(info.extension, Some("pdf"));
    }

    #[test]
    fn utf32_is_binary() {
        let little: Vec<u8> = "\u{FEFF}some text\n"
            .chars()
            .flat_map(|c| u32::from(c).to_le_bytes())
            .collect();
        assert!(is_binary(&little));
        let big: Vec<u8> = "\u{FEFF}some text\n"
            .chars()
            .flat_map(|c| u32::from(c).to_be_bytes())
            .collect();
        assert!(is_binary(&big));
    }

    #[test]
    fn only_the_first_bytes_are_examined() {
        let mut bytes = vec![b'a'; SNIFF_LEN];
        bytes.push(0);
        assert!(!is_binary(&bytes));
    }

    #[test]
    fn size_limits() {
        let limits = FileLimits {
            max_text_bytes: 1024,
        };
        assert_eq!(limits.check(1024), Ok(()));
        let error = limits.check(1536).expect_err("over the limit");
        assert_eq!(
            error,
            FileTooLarge {
                len: 1536,
                limit: 1024
            }
        );
        assert_eq!(
            error.to_string(),
            "the file is 1.5 KiB, over the 1.0 KiB limit for reading a file whole"
        );
        assert_eq!(FileLimits::default().max_text_bytes, DEFAULT_MAX_TEXT_BYTES);
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(ByteSize(0).to_string(), "0 bytes");
        assert_eq!(ByteSize(1023).to_string(), "1023 bytes");
        assert_eq!(ByteSize(16 * 1024 * 1024).to_string(), "16.0 MiB");
        assert_eq!(
            ByteSize(5 * 1024 * 1024 * 1024 + 512 * 1024 * 1024).to_string(),
            "5.5 GiB"
        );
    }
}
