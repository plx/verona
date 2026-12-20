//! Provider credentials, [`Scrubber`] and the marker used in output (#755).
//!
//! # Rules
//!
//! Keep credentials in [`Secret`] through resolution and dispatch. Read the
//! value only through [`ExposeSecret`] where the actual bytes are needed.
//! The backing [`SecretString`] zeroes its storage on drop.
//! Use [`Scrubber`] for matching literal and escaped credentials in text
//! and binary data. Callers own the locks and choose which values to register.
//! Use [`StreamScrubber`] on a chunked response and finish it at end of input.

use std::fmt;

pub use secrecy::ExposeSecret;
use secrecy::SecretString;

mod scrubber;
pub use scrubber::{Scrubber, StreamScrubber};

/// The replacement text in logs, tool output and recorded cassettes.
pub const REDACTED: &str = "[REDACTED]";

/// An API key or bearer token. Debug output always uses [`REDACTED`].
/// A secret implements neither `Display` nor `Serialize`.
///
/// ```
/// use verona_types::secret::{REDACTED, Secret};
/// let secret = Secret::new("sk-example");
/// assert_eq!(format!("{secret:?}"), REDACTED);
/// ```
///
/// ```compile_fail,E0277
/// use verona_types::secret::{REDACTED, Secret};
/// let secret = Secret::new("sk-example");
/// assert_eq!(format!("{secret}"), REDACTED);
/// ```
#[derive(Clone)]
pub struct Secret(SecretString);

impl Secret {
    /// Wrap a credential without changing its bytes.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(SecretString::from(value.into()))
    }

    /// Empty and whitespace-only values count as missing credentials.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.expose_secret().trim().is_empty()
    }
}

impl ExposeSecret<str> for Secret {
    fn expose_secret(&self) -> &str {
        self.0.expose_secret()
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<SecretString> for Secret {
    fn from(value: SecretString) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prints_only_the_fixed_marker() {
        let key = Secret::new("sk-ant-secret");
        assert_eq!(format!("{key:?}"), "[REDACTED]");
        assert_eq!(format!("{key:#?}"), REDACTED);
        assert_eq!(format!("{:?}", Some(key)), "Some([REDACTED])");
    }

    #[test]
    fn exposure_preserves_the_original_bytes() {
        let key = Secret::from(" abc ".to_owned());
        assert_eq!(key.expose_secret(), " abc ");
        assert_eq!(key.clone().expose_secret(), " abc ");
    }

    #[test]
    fn blank_detection() {
        assert!(Secret::new("").is_blank());
        assert!(Secret::new(" \n\t").is_blank());
        assert!(!Secret::new("k").is_blank());
    }
}
