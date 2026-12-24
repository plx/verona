//! [`GitOid`], the id of a Git object (#783).

use std::{borrow::Cow, fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use verona_types::error::ErrorChain;

/// The full id of a Git object: a commit, a tree or a blob.
///
/// Its text form is the one that Git prints: 40 lowercase hexadecimal digits,
/// or 64 in a repository that uses SHA-256. `Display`, `FromStr` and serde use
/// it. No other spelling is read, so a stored id is written back as it was.
///
/// ```
/// use verona_checkpoint::oid::GitOid;
///
/// let text = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// assert_eq!(text.parse::<GitOid>()?.to_string(), text);
/// assert!("4b825dc".parse::<GitOid>().is_err());
/// # Ok::<(), verona_checkpoint::oid::ParseGitOidError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitOid(gix::ObjectId);

impl GitOid {
    /// The id as `gix` takes it.
    pub(crate) const fn object_id(self) -> gix::ObjectId {
        self.0
    }
}

impl From<gix::ObjectId> for GitOid {
    fn from(id: gix::ObjectId) -> Self {
        Self(id)
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for GitOid {
    type Err = ParseGitOidError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let id = gix::ObjectId::from_hex(text.as_bytes()).map_err(ParseGitOidError::Invalid)?;
        // `gix` also reads uppercase digits.
        if text.bytes().any(|digit| digit.is_ascii_uppercase()) {
            return Err(ParseGitOidError::Uppercase);
        }
        Ok(Self(id))
    }
}

impl Serialize for GitOid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for GitOid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A serde error keeps only text, so give it the cause as well.
        Cow::<'de, str>::deserialize(deserializer)?
            .parse()
            .map_err(|error| de::Error::custom(ErrorChain::new(&error)))
    }
}

/// Why a text is not a [`GitOid`]. The message does not quote the text.
#[derive(Debug, thiserror::Error)]
pub enum ParseGitOidError {
    /// The text has another length, or a character that is no hexadecimal
    /// digit.
    #[error("expected a full Git object id")]
    Invalid(#[source] gix::Error),
    /// The text has uppercase digits.
    #[error("expected a Git object id in lowercase")]
    Uppercase,
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn only_a_full_lowercase_id_is_read() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        for (text, message) in [
            ("", "expected a full Git object id: "),
            ("main", "expected a full Git object id: "),
            (&full[1..], "expected a full Git object id: "),
            (
                "g123456789abcdef0123456789abcdef01234567",
                "expected a full Git object id: ",
            ),
            (
                "0123456789ABCDEF0123456789abcdef01234567",
                "expected a Git object id in lowercase",
            ),
        ] {
            let json = serde_json::to_string(text).unwrap();
            let error = serde_json::from_str::<GitOid>(&json).unwrap_err();
            assert!(error.to_string().starts_with(message), "{text}: {error}");
            assert!(text.parse::<GitOid>().is_err(), "{text}");
        }
        for json in ["1", "null", "[]"] {
            assert!(serde_json::from_str::<GitOid>(json).is_err(), "{json}");
        }
    }

    proptest! {
        #[test]
        fn an_id_keeps_its_text(text in "[0-9a-f]{40}|[0-9a-f]{64}") {
            let id: GitOid = text.parse().unwrap();
            prop_assert_eq!(id.to_string(), &text[..]);
            let json = format!("\"{text}\"");
            prop_assert_eq!(serde_json::to_string(&id).unwrap(), &json[..]);
            prop_assert_eq!(serde_json::from_str::<GitOid>(&json).unwrap(), id);
        }
    }
}
