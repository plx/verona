//! [`MediaType`], the media type of some bytes, such as `image/png` or
//! `text/plain; charset=utf-8`, and [`InvalidMediaType`].
//!
//! Owned by #772: `MediaType` in verona-types with case-insensitive essence
//! comparison.
//!
//! A media type is a validated string written by hand, because its
//! constants are built at compile time. It keeps its text exactly as given,
//! and `Eq` and `Hash` compare that text, so a value that is stored, hashed
//! or recorded never changes. Type and subtype names are case-insensitive
//! (RFC 6838, section 4.2), and parameters say nothing about what kind of
//! bytes a value names, so code that asks what a value is calls
//! [`MediaType::is`]. It compares the [essence](MediaType::essence), the
//! type and subtype without parameters, ignoring ASCII case:
//!
//! ```
//! use verona_types::MediaType;
//!
//! let given = MediaType::new("Image/PNG; name=chart.png")?;
//! assert!(given.is(&MediaType::IMAGE_PNG));
//! assert_ne!(given, MediaType::IMAGE_PNG);
//! assert_eq!(given.essence(), "Image/PNG");
//! assert_eq!(given.as_str(), "Image/PNG; name=chart.png");
//! # Ok::<(), verona_types::InvalidMediaType>(())
//! ```
//!
//! # Rules
//!
//! - Keep `Eq` and `Hash` exact, as `Borrow<str>` requires. Compare
//!   loosely only through [`MediaType::is`].
//! - Never tighten [`MediaType::new`]: the object store validates stored
//!   headers and bundle imports with it, so stored data must keep passing.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The media type of some bytes, such as `text/plain; charset=utf-8`.
///
/// A valid media type has a non-empty type and subtype separated by `/`,
/// optionally followed by parameters, and contains only printable ASCII and
/// spaces, and is at most [`MediaType::MAX_LEN`] bytes long. The value is
/// kept as given; it is not normalized.
///
/// `Eq` and `Hash` compare the text exactly, so `image/PNG` and `image/png`
/// are different values. To ask whether two values name the same type, call
/// [`MediaType::is`], which compares their [essences](MediaType::essence)
/// ignoring ASCII case.
///
/// Every constructor, `FromStr`, `TryFrom` and deserialization included,
/// runs the check in [`MediaType::new`]. Serialization writes the text as a
/// bare string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaType(Cow<'static, str>);

impl MediaType {
    /// `application/octet-stream`, for bytes of no particular type.
    pub const OCTET_STREAM: Self = Self(Cow::Borrowed("application/octet-stream"));
    /// `application/json`.
    pub const JSON: Self = Self(Cow::Borrowed("application/json"));
    /// `text/plain; charset=utf-8`.
    pub const TEXT_UTF8: Self = Self(Cow::Borrowed("text/plain; charset=utf-8"));
    /// `image/png`.
    pub const IMAGE_PNG: Self = Self(Cow::Borrowed("image/png"));
    /// `image/jpeg`.
    pub const IMAGE_JPEG: Self = Self(Cow::Borrowed("image/jpeg"));
    /// `image/gif`.
    pub const IMAGE_GIF: Self = Self(Cow::Borrowed("image/gif"));
    /// `image/webp`.
    pub const IMAGE_WEBP: Self = Self(Cow::Borrowed("image/webp"));
    /// `application/pdf`.
    pub const APPLICATION_PDF: Self = Self(Cow::Borrowed("application/pdf"));
    /// `text/plain`, with no parameters.
    pub const TEXT_PLAIN: Self = Self(Cow::Borrowed("text/plain"));

    /// The longest media type accepted, in bytes.
    pub const MAX_LEN: usize = 1024;

    /// Validates and wraps a media type.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidMediaType`] if `value` is not of the form
    /// `type/subtype` with optional parameters, or contains characters other
    /// than printable ASCII and spaces, or is longer than
    /// [`MediaType::MAX_LEN`] bytes.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidMediaType> {
        let value = value.into();
        let valid_chars = value.bytes().all(|b| b == b' ' || b.is_ascii_graphic());
        let valid_essence = essence_of(&value)
            .split_once('/')
            .is_some_and(|(ty, sub)| is_token(ty) && is_token(sub));
        if value.len() <= Self::MAX_LEN && valid_chars && valid_essence {
            Ok(Self(Cow::Owned(value)))
        } else {
            Err(InvalidMediaType { value })
        }
    }

    /// Returns the media type as a string, exactly as given.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The type and subtype without parameters or the spaces around them,
    /// in the case they were given: `Image/PNG` for
    /// ` Image/PNG ; name=chart.png`.
    #[must_use]
    pub fn essence(&self) -> &str {
        essence_of(&self.0)
    }

    /// The type name, the part of the [essence](Self::essence) before `/`,
    /// in the case it was given: `Image` for `Image/PNG; name=chart.png`.
    #[must_use]
    pub fn type_name(&self) -> &str {
        self.names().0
    }

    /// The subtype name, the part of the [essence](Self::essence) after
    /// `/`, in the case it was given: `PNG` for `Image/PNG; name=chart.png`.
    #[must_use]
    pub fn subtype_name(&self) -> &str {
        self.names().1
    }

    /// Whether `self` and `other` name the same type: whether their
    /// [essences](Self::essence) are equal ignoring ASCII case. Parameters
    /// are not compared, so `Image/PNG; name=chart.png` is
    /// [`MediaType::IMAGE_PNG`].
    #[must_use]
    pub fn is(&self, other: &MediaType) -> bool {
        self.essence().eq_ignore_ascii_case(other.essence())
    }

    fn names(&self) -> (&str, &str) {
        let essence = self.essence();
        // `new` and the constants guarantee a `/` in the essence.
        essence.split_once('/').unwrap_or((essence, ""))
    }
}

/// The text before the first `;`, without the spaces around it.
fn essence_of(value: &str) -> &str {
    value.split(';').next().unwrap_or_default().trim()
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for MediaType {
    type Err = InvalidMediaType;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for MediaType {
    type Error = InvalidMediaType;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for MediaType {
    type Error = InvalidMediaType;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<MediaType> for String {
    fn from(value: MediaType) -> Self {
        value.0.into_owned()
    }
}

impl AsRef<str> for MediaType {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

// Sound because the derived `Eq` and `Hash` compare and hash the text
// exactly as `str` does.
impl Borrow<str> for MediaType {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Serialize for MediaType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for MediaType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// The error returned when a string is not a valid [`MediaType`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid media type {value:?}")]
pub struct InvalidMediaType {
    value: String,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Every constant, with the text it must have.
    const CONSTANTS: [(MediaType, &str); 9] = [
        (MediaType::OCTET_STREAM, "application/octet-stream"),
        (MediaType::JSON, "application/json"),
        (MediaType::TEXT_UTF8, "text/plain; charset=utf-8"),
        (MediaType::IMAGE_PNG, "image/png"),
        (MediaType::IMAGE_JPEG, "image/jpeg"),
        (MediaType::IMAGE_GIF, "image/gif"),
        (MediaType::IMAGE_WEBP, "image/webp"),
        (MediaType::APPLICATION_PDF, "application/pdf"),
        (MediaType::TEXT_PLAIN, "text/plain"),
    ];

    #[test]
    fn media_type_validation() {
        assert!(MediaType::new("text/plain").is_ok());
        assert!(MediaType::new("application/vnd.verona+json; v=1").is_ok());
        assert!(MediaType::new("text").is_err());
        assert!(MediaType::new("text/").is_err());
        assert!(MediaType::new("/plain").is_err());
        assert!(MediaType::new("text/plain\nx").is_err());
        assert!(MediaType::new("").is_err());
        let longest = format!("text/plain; x={}", "a".repeat(MediaType::MAX_LEN - 14));
        assert_eq!(longest.len(), MediaType::MAX_LEN);
        assert!(MediaType::new(longest).is_ok());
        let too_long = format!("text/plain; x={}", "a".repeat(MediaType::MAX_LEN));
        assert!(MediaType::new(too_long).is_err());
        assert_eq!(MediaType::JSON.as_str(), "application/json");
        assert!(MediaType::new(MediaType::TEXT_UTF8.as_str()).is_ok());
    }

    #[test]
    fn every_constant_validates_and_keeps_its_text() {
        for (constant, text) in CONSTANTS {
            assert_eq!(constant.as_str(), text);
            assert_eq!(MediaType::new(text), Ok(constant));
        }
    }

    #[test]
    fn a_bare_subtype_is_not_a_media_type() {
        let error = MediaType::new("png").unwrap_err();
        assert_eq!(error.to_string(), r#"invalid media type "png""#);
        assert!("png".parse::<MediaType>().is_err());
        assert!(MediaType::try_from("png").is_err());
        assert!(MediaType::try_from(String::from("png")).is_err());
        assert!(serde_json::from_str::<MediaType>(r#""png""#).is_err());
    }

    #[test]
    fn the_essence_drops_parameters_and_spaces_but_keeps_case() {
        let cases = [
            ("image/PNG", "image/PNG", "image", "PNG"),
            ("Image/Png; x=y", "Image/Png", "Image", "Png"),
            (
                " application/pdf ; name=a.pdf",
                "application/pdf",
                "application",
                "pdf",
            ),
            ("text/plain; charset=utf-8", "text/plain", "text", "plain"),
            (
                "application/json",
                "application/json",
                "application",
                "json",
            ),
        ];
        for (text, essence, type_name, subtype_name) in cases {
            let media_type = MediaType::new(text).unwrap();
            assert_eq!(media_type.as_str(), text);
            assert_eq!(media_type.essence(), essence);
            assert_eq!(media_type.type_name(), type_name);
            assert_eq!(media_type.subtype_name(), subtype_name);
        }
    }

    #[test]
    fn is_ignores_case_and_parameters() {
        let png = MediaType::new("image/PNG").unwrap();
        assert!(png.is(&MediaType::IMAGE_PNG));
        assert!(MediaType::IMAGE_PNG.is(&png));
        assert!(!png.is(&MediaType::IMAGE_JPEG));

        let with_parameter = MediaType::new("Image/Png; x=y").unwrap();
        assert!(with_parameter.is(&MediaType::IMAGE_PNG));
        assert!(with_parameter.is(&png));

        let pdf = MediaType::new(" application/pdf ; name=a.pdf").unwrap();
        assert!(pdf.is(&MediaType::APPLICATION_PDF));
        assert!(!pdf.is(&MediaType::TEXT_PLAIN));

        assert!(MediaType::TEXT_UTF8.is(&MediaType::TEXT_PLAIN));
        assert!(
            !MediaType::new("image/pngx")
                .unwrap()
                .is(&MediaType::IMAGE_PNG)
        );
        assert!(
            !MediaType::new("image/svg+xml")
                .unwrap()
                .is(&MediaType::IMAGE_PNG)
        );
    }

    #[test]
    fn equality_and_hashing_stay_exact() {
        let upper = MediaType::new("image/PNG").unwrap();
        assert_ne!(upper, MediaType::IMAGE_PNG);
        assert_ne!(
            MediaType::new("image/png; x=y").unwrap(),
            MediaType::IMAGE_PNG
        );
        assert_eq!(MediaType::new("image/png").unwrap(), MediaType::IMAGE_PNG);

        let seen = HashMap::from([(upper, 1), (MediaType::IMAGE_PNG, 2)]);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen.get("image/PNG"), Some(&1));
        assert_eq!(seen.get("image/png"), Some(&2));
        assert_eq!(seen.get("Image/png"), None);
    }

    #[test]
    fn json_keeps_the_text_exactly() {
        for text in [
            "image/PNG",
            "Image/Png; x=y",
            " application/pdf ; name=a.pdf",
        ] {
            let media_type = MediaType::new(text).unwrap();
            let json = serde_json::to_string(&media_type).unwrap();
            assert_eq!(json, serde_json::to_string(text).unwrap());
            assert_eq!(
                serde_json::from_str::<MediaType>(&json).unwrap(),
                media_type
            );
            assert_eq!(String::from(media_type), text);
        }
    }
}
