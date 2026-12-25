//! [`Blake3Digest`], the one BLAKE3 digest type, its two text forms, and
//! the [`SpillHandle`] that names a stored digest to the model.
//!
//! Owned by the issue "One BLAKE3 digest type" (#760).
//!
//! A digest has two text forms, and code names the one it writes:
//!
//! - **Bare hex**: 64 lowercase hex digits. [`Blake3Digest::to_hex`] and
//!   [`Blake3Digest::from_hex`] write and read it, and so do `Display`,
//!   `FromStr` and serde. The object store names its files with it.
//! - **Prefixed**: `blake3:` followed by the same 64 digits.
//!   [`Blake3Digest::to_prefixed`] and [`Blake3Digest::parse_prefixed`] write
//!   and read it, and a field serializes in it with
//!   `#[serde(with = "verona_types::digest::prefixed")]`. Journal
//!   references (`verona_model::id::ObjectRef`) use it.
//!
//! Both parsers accept only lowercase digits, so each digest has exactly one
//! spelling in each form.
//!
//! A [`SpillHandle`] writes a digest a third way, `spill:` followed by the
//! bare form, for the model to read spilled tool output with. It lives here
//! so that `verona-context`, which writes handles, and `verona-store`, which
//! follows them when it bundles a session, share one definition.
//!
//! # Rules
//!
//! - Keep `Display`, `FromStr` and serde in the bare form. Stored object
//!   paths and decision hashes are written in it.
//! - Offer the prefixed form only by name: [`Blake3Digest::to_prefixed`],
//!   [`Blake3Digest::parse_prefixed`] and [`prefixed`].
//! - Both parsers accept only 64 lowercase hex digits.
//! - [`SpillHandle`] writes `spill:` and the bare form, which the model sees
//!   and writes back and stored tool results hold. Keep it byte-identical,
//!   and keep its parser taking the bare digest the model may write back.
//! - A change to any form, or to what a parser accepts, shows that stored
//!   values still read.
//! - `ObjectRef` is named by the spec, so it stays in `verona_model::id` and
//!   wraps a [`Blake3Digest`] from this crate.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The BLAKE3 digest of some bytes: 32 bytes, compared and ordered as bytes.
///
/// `Display`, `FromStr` and serde use the bare form, 64 lowercase hex
/// digits. The prefixed form, `blake3:` and the same digits, is available
/// only by name: [`to_prefixed`](Self::to_prefixed),
/// [`parse_prefixed`](Self::parse_prefixed) and the [`prefixed`] serde
/// helper. `Debug` writes `Blake3Digest(` and the bare form.
///
/// ```
/// use verona_types::Blake3Digest;
///
/// let digest = Blake3Digest::of(b"");
/// let hex = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
/// assert_eq!(digest.to_hex(), hex);
/// assert_eq!(digest.to_prefixed(), format!("blake3:{hex}"));
/// assert_eq!(Blake3Digest::from_hex(hex)?, digest);
/// assert_eq!(Blake3Digest::parse_prefixed(&format!("blake3:{hex}"))?, digest);
/// assert!(Blake3Digest::from_hex(&hex.to_uppercase()).is_err());
/// # Ok::<(), verona_types::ParseDigestError>(())
/// ```
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blake3Digest([u8; Blake3Digest::LEN]);

impl Blake3Digest {
    /// The length of a digest in bytes.
    pub const LEN: usize = blake3::OUT_LEN;

    /// The start of the prefixed text form, naming the hash function.
    pub const PREFIX: &'static str = "blake3:";

    /// The number of hex digits in either text form.
    const HEX_LEN: usize = 2 * Self::LEN;

    /// Computes the digest of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self::from(blake3::hash(bytes))
    }

    /// Wraps digest bytes computed elsewhere, such as by a streaming
    /// [`blake3::Hasher`].
    #[must_use]
    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The 32 digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// The bare text form: 64 lowercase hex digits.
    #[must_use]
    pub fn to_hex(&self) -> String {
        self.to_string()
    }

    /// Parses the bare text form.
    ///
    /// # Errors
    ///
    /// Returns [`ParseDigestError`] unless `text` is exactly 64 lowercase
    /// hex digits.
    pub fn from_hex(text: &str) -> Result<Self, ParseDigestError> {
        Self::decode(text).ok_or_else(|| ParseDigestError::new(text, TextForm::Hex))
    }

    /// The prefixed text form: `blake3:` followed by 64 lowercase hex
    /// digits.
    #[must_use]
    pub fn to_prefixed(&self) -> String {
        format!("{}{self}", Self::PREFIX)
    }

    /// Parses the prefixed text form.
    ///
    /// # Errors
    ///
    /// Returns [`ParseDigestError`] unless `text` is `blake3:` followed by
    /// exactly 64 lowercase hex digits.
    pub fn parse_prefixed(text: &str) -> Result<Self, ParseDigestError> {
        text.strip_prefix(Self::PREFIX)
            .and_then(Self::decode)
            .ok_or_else(|| ParseDigestError::new(text, TextForm::Prefixed))
    }

    /// Decodes 64 lowercase hex digits, or returns `None`.
    fn decode(hex: &str) -> Option<Self> {
        let lower_hex = |b: &u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        if hex.len() != Self::HEX_LEN || !hex.as_bytes().iter().all(lower_hex) {
            return None;
        }
        let nibble = |digit: u8| match digit {
            b'0'..=b'9' => digit - b'0',
            // Every digit is lowercase hex, checked above.
            _ => digit - b'a' + 10,
        };
        let mut bytes = [0_u8; Self::LEN];
        let (pairs, _) = hex.as_bytes().as_chunks::<2>();
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (nibble(*high) << 4) | nibble(*low);
        }
        Some(Self(bytes))
    }
}

impl From<blake3::Hash> for Blake3Digest {
    fn from(hash: blake3::Hash) -> Self {
        Self(*hash.as_bytes())
    }
}

impl fmt::Display for Blake3Digest {
    /// Writes the bare form, 64 lowercase hex digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&blake3::Hash::from_bytes(self.0).to_hex())
    }
}

impl fmt::Debug for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blake3Digest({self})")
    }
}

impl FromStr for Blake3Digest {
    type Err = ParseDigestError;

    /// Parses the bare form, as [`from_hex`](Blake3Digest::from_hex) does.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::from_hex(text)
    }
}

impl Serialize for Blake3Digest {
    /// Writes the bare form as a string.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Blake3Digest {
    /// Reads the bare form from a string.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        Self::from_hex(&text).map_err(serde::de::Error::custom)
    }
}

/// Serde helpers that write and read a [`Blake3Digest`] in the prefixed
/// form, `blake3:` followed by 64 lowercase hex digits.
///
/// ```
/// use serde::{Deserialize, Serialize};
/// use verona_types::Blake3Digest;
///
/// #[derive(Serialize, Deserialize)]
/// struct Record {
///     #[serde(with = "verona_types::digest::prefixed")]
///     digest: Blake3Digest,
/// }
///
/// let record = Record { digest: Blake3Digest::of(b"") };
/// let json = serde_json::to_string(&record)?;
/// assert_eq!(
///     json,
///     r#"{"digest":"blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"}"#
/// );
/// assert_eq!(serde_json::from_str::<Record>(&json)?.digest, record.digest);
/// # Ok::<(), serde_json::Error>(())
/// ```
pub mod prefixed {
    use std::borrow::Cow;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::Blake3Digest;

    /// Writes `digest` in the prefixed form.
    ///
    /// # Errors
    ///
    /// Returns the serializer's error.
    pub fn serialize<S: Serializer>(
        digest: &Blake3Digest,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{}{digest}", Blake3Digest::PREFIX))
    }

    /// Reads a digest in the prefixed form.
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error, or a custom error that carries the
    /// [`ParseDigestError`](super::ParseDigestError) when the string is not
    /// in the prefixed form.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Blake3Digest, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        Blake3Digest::parse_prefixed(&text).map_err(serde::de::Error::custom)
    }
}

/// The handle the model uses to read spilled output: the digest of the full
/// text in the object store.
///
/// Displays as `spill:` followed by the digest's 64 hexadecimal characters,
/// and serializes as that string. Parsing also accepts the bare digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpillHandle(Blake3Digest);

impl SpillHandle {
    /// The prefix of a handle's text form.
    pub const PREFIX: &'static str = "spill:";

    /// The handle for the object with this digest.
    #[must_use]
    pub const fn from_digest(digest: Blake3Digest) -> Self {
        Self(digest)
    }

    /// The digest of the full output in the object store.
    #[must_use]
    pub const fn digest(&self) -> Blake3Digest {
        self.0
    }
}

impl fmt::Display for SpillHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", Self::PREFIX, self.0)
    }
}

impl fmt::Debug for SpillHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpillHandle({self})")
    }
}

/// The error returned when a string is not a valid [`SpillHandle`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid spill handle {input:?}: expected `spill:` and 64 lowercase hexadecimal characters"
)]
pub struct ParseSpillHandleError {
    input: String,
}

impl FromStr for SpillHandle {
    type Err = ParseSpillHandleError;

    #[expect(
        clippy::map_err_ignore,
        reason = "the digest's error quotes the same text and gives the rule for a bare digest"
    )]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s.trim().strip_prefix(Self::PREFIX).unwrap_or(s.trim());
        hex.parse().map(Self).map_err(|_| ParseSpillHandleError {
            input: s.to_owned(),
        })
    }
}

impl Serialize for SpillHandle {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SpillHandle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = Cow::<'de, str>::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Which text form a parser expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextForm {
    /// 64 lowercase hex digits.
    Hex,
    /// `blake3:` followed by 64 lowercase hex digits.
    Prefixed,
}

impl fmt::Display for TextForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hex => f.write_str("64 lowercase hexadecimal characters"),
            Self::Prefixed => write!(
                f,
                "`{}` followed by 64 lowercase hexadecimal characters",
                Blake3Digest::PREFIX
            ),
        }
    }
}

/// Text that is not a [`Blake3Digest`] in the form the parser reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid digest {input:?}: expected {expected}")]
pub struct ParseDigestError {
    /// The text that was given.
    input: String,
    /// The form the parser reads.
    expected: TextForm,
}

impl ParseDigestError {
    fn new(input: &str, expected: TextForm) -> Self {
        Self {
            input: input.to_owned(),
            expected,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::{Blake3Digest, ParseDigestError, SpillHandle, TextForm};

    /// The digest of no bytes, from `ObjectRef`'s test on main.
    const EMPTY_HEX: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

    /// The digest of `hello`, from the store `Digest`'s test on main.
    const HELLO_HEX: &str = "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f";

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Prefixed {
        #[serde(with = "super::prefixed")]
        digest: Blake3Digest,
    }

    /// Inputs that neither parser accepts once the form's prefix, if any, is
    /// put in front.
    fn bad_hex() -> Vec<String> {
        vec![
            String::new(),
            EMPTY_HEX.to_uppercase(),
            format!("{}A{}", &EMPTY_HEX[..10], &EMPTY_HEX[11..]),
            EMPTY_HEX[1..].to_owned(),
            EMPTY_HEX[..62].to_owned(),
            format!("{EMPTY_HEX}0"),
            format!("{EMPTY_HEX}{EMPTY_HEX}"),
            format!("{}g", &EMPTY_HEX[1..]),
            format!("{}-", &EMPTY_HEX[1..]),
            format!(" {}", &EMPTY_HEX[1..]),
            format!("{EMPTY_HEX}\n"),
            format!("0x{}", &EMPTY_HEX[2..]),
            // 64 bytes, but one digit is a two-byte character.
            format!("{}é", &EMPTY_HEX[2..]),
        ]
    }

    #[test]
    fn of_is_the_blake3_hash() {
        let digest = Blake3Digest::of(b"hello");
        assert_eq!(digest.as_bytes(), blake3::hash(b"hello").as_bytes());
        assert_eq!(Blake3Digest::from(blake3::hash(b"hello")), digest);
        assert_eq!(Blake3Digest::from_bytes(*digest.as_bytes()), digest);
        assert_eq!(digest.to_hex(), HELLO_HEX);
        assert_eq!(Blake3Digest::of(b"").to_hex(), EMPTY_HEX);
    }

    #[test]
    fn both_forms_round_trip() {
        for bytes in [[0_u8; 32], [0xff; 32], *Blake3Digest::of(b"x").as_bytes()] {
            let digest = Blake3Digest::from_bytes(bytes);
            assert_eq!(Blake3Digest::from_hex(&digest.to_hex()), Ok(digest));
            assert_eq!(digest.to_hex().parse(), Ok(digest));
            assert_eq!(
                Blake3Digest::parse_prefixed(&digest.to_prefixed()),
                Ok(digest)
            );
        }
        // Every hex digit appears in both halves of a byte.
        let mut counting = [0_u8; 32];
        for (byte, value) in counting.iter_mut().zip(0_u8..) {
            *byte = value.wrapping_mul(9);
        }
        let digest = Blake3Digest::from_bytes(counting);
        assert_eq!(
            digest.to_hex(),
            "0009121b242d363f48515a636c757e879099a2abb4bdc6cfd8e1eaf3fc050e17"
        );
        assert_eq!(Blake3Digest::from_hex(&digest.to_hex()), Ok(digest));
    }

    #[test]
    fn the_text_forms_differ_only_by_the_prefix() {
        let digest = Blake3Digest::of(b"");
        assert_eq!(digest.to_string(), EMPTY_HEX);
        assert_eq!(digest.to_hex(), EMPTY_HEX);
        assert_eq!(digest.to_prefixed(), format!("blake3:{EMPTY_HEX}"));
        assert_eq!(format!("{digest:?}"), format!("Blake3Digest({EMPTY_HEX})"));
    }

    #[test]
    fn the_hex_parser_rejects_anything_but_64_lowercase_hex_digits() {
        for bad in bad_hex() {
            assert_eq!(
                Blake3Digest::from_hex(&bad),
                Err(ParseDigestError::new(&bad, TextForm::Hex)),
                "{bad:?} parsed"
            );
            assert!(bad.parse::<Blake3Digest>().is_err(), "{bad:?} parsed");
        }
        // The prefixed form is not bare hex.
        assert!(Blake3Digest::from_hex(&format!("blake3:{EMPTY_HEX}")).is_err());
    }

    #[test]
    fn the_prefixed_parser_rejects_anything_but_the_prefix_and_64_lowercase_hex_digits() {
        for bad in bad_hex() {
            let text = format!("blake3:{bad}");
            assert_eq!(
                Blake3Digest::parse_prefixed(&text),
                Err(ParseDigestError::new(&text, TextForm::Prefixed)),
                "{text:?} parsed"
            );
        }
        for bad in [
            EMPTY_HEX.to_owned(),
            format!("BLAKE3:{EMPTY_HEX}"),
            format!("blake3 {EMPTY_HEX}"),
            format!("blake3::{EMPTY_HEX}"),
            format!("sha256:{EMPTY_HEX}"),
            format!(" blake3:{EMPTY_HEX}"),
            format!("spill:{EMPTY_HEX}"),
        ] {
            assert!(
                Blake3Digest::parse_prefixed(&bad).is_err(),
                "{bad:?} parsed"
            );
        }
    }

    #[test]
    fn errors_name_the_input_and_the_form() {
        assert_eq!(
            Blake3Digest::from_hex("abc").unwrap_err().to_string(),
            r#"invalid digest "abc": expected 64 lowercase hexadecimal characters"#
        );
        assert_eq!(
            Blake3Digest::parse_prefixed("abc").unwrap_err().to_string(),
            r#"invalid digest "abc": expected `blake3:` followed by 64 lowercase hexadecimal characters"#
        );
    }

    #[test]
    fn serde_writes_the_bare_form() {
        // The JSON main's store `Digest` wrote for the same bytes.
        let digest = Blake3Digest::of(b"hello");
        let json = serde_json::to_string(&digest).unwrap();
        assert_eq!(json, format!("\"{HELLO_HEX}\""));
        assert_eq!(serde_json::from_str::<Blake3Digest>(&json).unwrap(), digest);
        let value = serde_json::to_value(digest).unwrap();
        assert_eq!(
            serde_json::from_value::<Blake3Digest>(value).unwrap(),
            digest
        );
        for bad in [
            format!("\"blake3:{HELLO_HEX}\""),
            format!("\"{}\"", HELLO_HEX.to_uppercase()),
            "7".to_owned(),
        ] {
            assert!(
                serde_json::from_str::<Blake3Digest>(&bad).is_err(),
                "{bad} parsed"
            );
        }
    }

    #[test]
    fn the_serde_helper_writes_the_prefixed_form() {
        // The JSON main's `ObjectRef` wrote for the same bytes.
        let record = Prefixed {
            digest: Blake3Digest::of(b""),
        };
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(json, format!(r#"{{"digest":"blake3:{EMPTY_HEX}"}}"#));
        assert_eq!(serde_json::from_str::<Prefixed>(&json).unwrap(), record);
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(serde_json::from_value::<Prefixed>(value).unwrap(), record);
        for bad in [
            format!(r#"{{"digest":"{EMPTY_HEX}"}}"#),
            format!(r#"{{"digest":"blake3:{}"}}"#, EMPTY_HEX.to_uppercase()),
            r#"{"digest":7}"#.to_owned(),
        ] {
            assert!(
                serde_json::from_str::<Prefixed>(&bad).is_err(),
                "{bad} parsed"
            );
        }
    }

    #[test]
    fn handles_display_parse_and_serialize() {
        let handle = SpillHandle::from_digest(Blake3Digest::of(b"output"));
        let text = handle.to_string();
        assert_eq!(text, format!("spill:{}", Blake3Digest::of(b"output")));
        assert_eq!(text.parse::<SpillHandle>(), Ok(handle));
        assert_eq!(handle.digest().to_hex().parse::<SpillHandle>(), Ok(handle));
        assert!("spill:nope".parse::<SpillHandle>().is_err());
        assert_eq!(
            serde_json::to_value(handle).expect("serializes"),
            serde_json::json!(text)
        );
        let back: SpillHandle =
            serde_json::from_value(serde_json::json!(text)).expect("deserializes");
        assert_eq!(back, handle);
    }

    #[test]
    fn a_handle_is_spill_and_the_bare_form() {
        // The text main's `SpillHandle` wrote for the same bytes.
        let handle = SpillHandle::from_digest(Blake3Digest::of(b"hello"));
        assert_eq!(handle.to_string(), format!("spill:{HELLO_HEX}"));
        assert_eq!(
            format!("{handle:?}"),
            format!("SpillHandle(spill:{HELLO_HEX})")
        );
        assert_eq!(
            serde_json::to_string(&handle).unwrap(),
            format!("\"spill:{HELLO_HEX}\"")
        );
        // The model writes handles back, so parsing trims and also takes the
        // bare digest, but nothing else.
        for good in [
            format!("spill:{HELLO_HEX}"),
            format!("  spill:{HELLO_HEX}\n"),
            HELLO_HEX.to_owned(),
        ] {
            assert_eq!(good.parse::<SpillHandle>(), Ok(handle), "{good:?}");
        }
        for bad in [
            format!("blake3:{HELLO_HEX}"),
            format!("spill:{}", HELLO_HEX.to_uppercase()),
            format!("spill:spill:{HELLO_HEX}"),
            format!("spill:{}", &HELLO_HEX[1..]),
        ] {
            let error = bad.parse::<SpillHandle>().unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "invalid spill handle {bad:?}: expected `spill:` and 64 lowercase hexadecimal characters"
                )
            );
        }
    }

    #[test]
    fn order_is_the_order_of_the_bytes() {
        let low = Blake3Digest::from_bytes([0; 32]);
        let mut high_bytes = [0; 32];
        high_bytes[0] = 1;
        let high = Blake3Digest::from_bytes(high_bytes);
        assert!(low < high);
        assert!(low.to_hex() < high.to_hex());
    }
}
