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
//! assert_eq!(given.essence(), Some("Image/PNG"));
//! assert_eq!(given.as_str(), "Image/PNG; name=chart.png");
//! # Ok::<(), verona_types::InvalidMediaType>(())
//! ```
//!
//! # Recorded values
//!
//! Content blocks, tool results and client input held their media type as a
//! `String` before this type existed, and an MCP server or a client could
//! send any string. Those records must still load and keep their exact
//! bytes, because they are journaled and feed object digests. So the fields
//! that hold recorded values read through
//! [`MediaType::deserialize_recorded`], which keeps text that does not
//! validate as an *unrecognized* media type. An unrecognized value writes
//! its text back unchanged, has no essence, and [`MediaType::is`] matches it
//! with nothing, not even itself. Nothing else builds one: [`MediaType::new`],
//! the constants, `FromStr`, `TryFrom` and the `Deserialize` impl all reject
//! text that does not validate.
//!
//! ```
//! use verona_types::MediaType;
//!
//! #[derive(serde::Deserialize, serde::Serialize)]
//! struct Recorded {
//!     #[serde(deserialize_with = "MediaType::deserialize_recorded")]
//!     media_type: MediaType,
//! }
//!
//! let json = r#"{"media_type":"png"}"#;
//! let recorded: Recorded = serde_json::from_str(json)?;
//! assert_eq!(recorded.media_type.as_str(), "png");
//! assert_eq!(recorded.media_type.essence(), None);
//! assert!(recorded.media_type.validate().is_err());
//! assert_eq!(serde_json::to_string(&recorded)?, json);
//! # Ok::<(), serde_json::Error>(())
//! ```
//!
//! # Rules
//!
//! - Keep `Eq` and `Hash` exact, as `Borrow<str>` requires. Compare
//!   loosely only through [`MediaType::is`].
//! - Never tighten [`MediaType::new`]: the object store validates stored
//!   headers and bundle imports with it, so stored data must keep passing.
//! - Only [`MediaType::deserialize_recorded`] builds an unrecognized media
//!   type. Add no other way to build one, and use it only on fields that
//!   hold recorded values.
//! - A field read through [`MediaType::deserialize_recorded`] holds recorded
//!   values, and its comment says so. New values for it are checked where
//!   they enter, with [`MediaType::new`] or [`MediaType::validate`], and
//!   every comparison goes through [`MediaType::is`], which matches an
//!   unrecognized value with nothing.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::hash::{Hash, Hasher};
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
/// runs the check in [`MediaType::new`]. The one exception is
/// [`MediaType::deserialize_recorded`], for fields that hold recorded
/// values: it keeps text that fails the check as an unrecognized value,
/// which has no essence and matches no type. Serialization writes the text
/// as a bare string.
#[derive(Clone)]
pub struct MediaType(Repr);

/// The text of a [`MediaType`], and whether it passed the check.
///
/// Which variant holds a text depends only on the text, so comparing and
/// hashing the text alone agrees with comparing the variants.
#[derive(Clone)]
enum Repr {
    /// Text that passed the check in [`MediaType::new`].
    Valid(Cow<'static, str>),
    /// Recorded text that failed it, kept by
    /// [`MediaType::deserialize_recorded`].
    Unrecognized(String),
}

impl MediaType {
    /// `application/octet-stream`, for bytes of no particular type.
    pub const OCTET_STREAM: Self = Self::constant("application/octet-stream");
    /// `application/json`.
    pub const JSON: Self = Self::constant("application/json");
    /// `text/plain; charset=utf-8`.
    pub const TEXT_UTF8: Self = Self::constant("text/plain; charset=utf-8");
    /// `image/png`.
    pub const IMAGE_PNG: Self = Self::constant("image/png");
    /// `image/jpeg`.
    pub const IMAGE_JPEG: Self = Self::constant("image/jpeg");
    /// `image/gif`.
    pub const IMAGE_GIF: Self = Self::constant("image/gif");
    /// `image/webp`.
    pub const IMAGE_WEBP: Self = Self::constant("image/webp");
    /// `application/pdf`.
    pub const APPLICATION_PDF: Self = Self::constant("application/pdf");
    /// `text/plain`, with no parameters.
    pub const TEXT_PLAIN: Self = Self::constant("text/plain");

    /// The longest media type accepted, in bytes.
    pub const MAX_LEN: usize = 1024;

    /// A constant, whose text a test checks against [`MediaType::new`].
    const fn constant(text: &'static str) -> Self {
        Self(Repr::Valid(Cow::Borrowed(text)))
    }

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
            Ok(Self(Repr::Valid(Cow::Owned(value))))
        } else {
            Err(InvalidMediaType { value })
        }
    }

    /// Reads a media type from recorded content, for use as
    /// `#[serde(deserialize_with = "MediaType::deserialize_recorded")]`.
    ///
    /// Text that passes the check in [`MediaType::new`] reads as it would
    /// there. Text that fails it reads as an unrecognized value rather than
    /// failing, so content recorded before the field had this type, or sent
    /// by an MCP server or a client that could send any string, still loads
    /// and serializes back to the same bytes. An unrecognized value has no
    /// [essence](Self::essence), and [`MediaType::is`] matches it with
    /// nothing. Use this only on fields that hold recorded values, and check
    /// new values where they enter with [`MediaType::new`] or
    /// [`MediaType::validate`].
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error if the value is not a string.
    pub fn deserialize_recorded<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(Self::new(text)
            .unwrap_or_else(|InvalidMediaType { value }| Self(Repr::Unrecognized(value))))
    }

    /// Returns the media type as a string, exactly as given.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Valid(text) => text,
            Repr::Unrecognized(text) => text,
        }
    }

    /// Checks that the value passed the check in [`MediaType::new`]. Only
    /// an unrecognized value, read by [`MediaType::deserialize_recorded`],
    /// fails.
    ///
    /// # Errors
    ///
    /// Returns the [`InvalidMediaType`] that [`MediaType::new`] returns for
    /// the same text.
    pub fn validate(&self) -> Result<(), InvalidMediaType> {
        match &self.0 {
            Repr::Valid(_) => Ok(()),
            Repr::Unrecognized(text) => Err(InvalidMediaType {
                value: text.clone(),
            }),
        }
    }

    /// The type and subtype without parameters or the spaces around them,
    /// in the case they were given: `Image/PNG` for
    /// ` Image/PNG ; name=chart.png`. `None` for an unrecognized value.
    #[must_use]
    pub fn essence(&self) -> Option<&str> {
        match &self.0 {
            Repr::Valid(text) => Some(essence_of(text)),
            Repr::Unrecognized(_) => None,
        }
    }

    /// The type name, the part of the [essence](Self::essence) before `/`,
    /// in the case it was given: `Image` for `Image/PNG; name=chart.png`.
    /// `None` for an unrecognized value.
    #[must_use]
    pub fn type_name(&self) -> Option<&str> {
        self.names().map(|(type_name, _)| type_name)
    }

    /// Whether this is a recognized image type, ignoring case and parameters.
    #[must_use]
    pub fn is_image(&self) -> bool {
        self.type_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("image"))
    }

    /// The subtype name, the part of the [essence](Self::essence) after
    /// `/`, in the case it was given: `PNG` for `Image/PNG; name=chart.png`.
    /// `None` for an unrecognized value.
    #[must_use]
    pub fn subtype_name(&self) -> Option<&str> {
        self.names().map(|(_, subtype_name)| subtype_name)
    }

    /// Whether `self` and `other` name the same type: whether their
    /// [essences](Self::essence) are equal ignoring ASCII case. Parameters
    /// are not compared, so `Image/PNG; name=chart.png` is
    /// [`MediaType::IMAGE_PNG`]. An unrecognized value has no essence, so it
    /// is no type, not even its own.
    #[must_use]
    pub fn is(&self, other: &MediaType) -> bool {
        self.essence()
            .zip(other.essence())
            .is_some_and(|(ours, theirs)| ours.eq_ignore_ascii_case(theirs))
    }

    fn names(&self) -> Option<(&str, &str)> {
        // `new` and the constants guarantee a `/` in the essence.
        self.essence()?.split_once('/')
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

// `Eq` and `Hash` compare and hash the text alone, as `str` does, which keeps
// `Borrow<str>` sound. The text decides the variant, so this agrees with
// comparing the variants too.
impl PartialEq for MediaType {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for MediaType {}

impl Hash for MediaType {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Valid(text) => f.debug_tuple("MediaType").field(text).finish(),
            Repr::Unrecognized(text) => f
                .debug_struct("MediaType")
                .field("unrecognized", text)
                .finish(),
        }
    }
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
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
        match value.0 {
            Repr::Valid(text) => text.into_owned(),
            Repr::Unrecognized(text) => text,
        }
    }
}

impl AsRef<str> for MediaType {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for MediaType {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for MediaType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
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

    /// A field that holds a recorded media type.
    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    struct Recorded {
        #[serde(deserialize_with = "MediaType::deserialize_recorded")]
        media_type: MediaType,
    }

    fn recorded(text: &str) -> MediaType {
        let json = serde_json::json!({ "media_type": text });
        serde_json::from_value::<Recorded>(json).unwrap().media_type
    }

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
            assert_eq!(constant.validate(), Ok(()));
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
            assert_eq!(media_type.essence(), Some(essence));
            assert_eq!(media_type.type_name(), Some(type_name));
            assert_eq!(media_type.subtype_name(), Some(subtype_name));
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

        let seen = HashMap::from([(upper, 1), (MediaType::IMAGE_PNG, 2), (recorded("png"), 3)]);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen.get("image/PNG"), Some(&1));
        assert_eq!(seen.get("image/png"), Some(&2));
        assert_eq!(seen.get("png"), Some(&3));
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

    #[test]
    fn a_recorded_valid_value_reads_as_new_would() {
        for text in [
            "image/PNG",
            "Image/Png; x=y",
            " application/pdf ; name=a.pdf",
        ] {
            let media_type = recorded(text);
            assert_eq!(media_type, MediaType::new(text).unwrap());
            assert_eq!(media_type.validate(), Ok(()));
            assert!(media_type.essence().is_some());
        }
        assert!(recorded("image/PNG").is(&MediaType::IMAGE_PNG));
        assert!(recorded("Image/PNG; name=chart.png").is_image());
        assert!(!recorded("application/pdf; name=image.png").is_image());
    }

    #[test]
    fn a_recorded_invalid_value_keeps_its_text_and_has_no_essence() {
        for text in ["png", "", "image/", "image/png\tx", "image/pñg"] {
            let json = serde_json::to_string(&serde_json::json!({ "media_type": text })).unwrap();
            let read: Recorded = serde_json::from_str(&json).unwrap();
            let media_type = &read.media_type;

            assert_eq!(serde_json::to_string(&read).unwrap(), json);
            assert_eq!(media_type.as_str(), text);
            assert_eq!(media_type.to_string(), text);
            assert_eq!(String::from(media_type.clone()), text);
            assert_eq!(media_type.essence(), None);
            assert_eq!(media_type.type_name(), None);
            assert!(!media_type.is_image());
            assert_eq!(media_type.subtype_name(), None);
            assert_eq!(media_type.validate(), MediaType::new(text).map(|_| ()));
            assert!(MediaType::new(text).is_err());
            assert!(
                serde_json::from_str::<MediaType>(&serde_json::to_string(text).unwrap()).is_err()
            );
        }
    }

    #[test]
    fn an_unrecognized_value_matches_nothing() {
        let png = recorded("png");
        assert_eq!(png, recorded("png"));
        assert!(!png.is(&png));
        assert!(!png.is(&recorded("png")));
        for (constant, _) in CONSTANTS {
            assert!(!png.is(&constant));
            assert!(!constant.is(&png));
        }
        assert_ne!(png, MediaType::IMAGE_PNG);
        assert_eq!(
            png.validate().unwrap_err().to_string(),
            r#"invalid media type "png""#
        );
        assert_eq!(format!("{png:?}"), r#"MediaType { unrecognized: "png" }"#);
        assert_eq!(
            format!("{:?}", MediaType::IMAGE_PNG),
            r#"MediaType("image/png")"#
        );
    }

    #[test]
    fn the_recorded_path_still_requires_a_string() {
        let json = serde_json::json!({ "media_type": 1 });
        assert!(serde_json::from_value::<Recorded>(json).is_err());
    }
}
