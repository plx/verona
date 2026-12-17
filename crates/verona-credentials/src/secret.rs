//! Secret wrapper types and string redaction.
//!
//! Owned by #54: Resolve API keys from environment and config.
//!
//! [`ApiKey`] wraps a [`SecretString`] so that a key cannot reach a log, a
//! panic message or model context by accident: its `Debug` and `Display`
//! output is the [`REDACTED`] marker, it has no `Serialize` impl, and its
//! memory is zeroed on drop. Reading the value takes an explicit call to
//! [`ExposeSecret::expose_secret`].
//!
//! [`Redactor`] scrubs known secret values out of text that is about to leave
//! the process, such as tool output or an error message.

use std::fmt;

pub use secrecy::{ExposeSecret, SecretString};

/// The marker printed in place of a secret value.
pub const REDACTED: &str = "[REDACTED]";

/// An API key or bearer token.
///
/// `Debug` prints `ApiKey([REDACTED])` and `Display` prints `[REDACTED]`, so
/// formatting a key, or a struct that holds one, never shows its value.
///
/// ```
/// use verona_credentials::secret::{ApiKey, ExposeSecret};
///
/// let key = ApiKey::new("sk-example");
/// assert_eq!(format!("{key:?}"), "ApiKey([REDACTED])");
/// assert_eq!(key.to_string(), "[REDACTED]");
/// assert_eq!(key.expose_secret(), "sk-example");
/// ```
#[derive(Clone)]
pub struct ApiKey(SecretString);

impl ApiKey {
    /// Wraps a key value.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(SecretString::from(value.into()))
    }

    /// Returns `true` if the key is empty or only whitespace.
    ///
    /// The resolver treats such a key as absent.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.0.expose_secret().trim().is_empty()
    }
}

impl ExposeSecret<str> for ApiKey {
    fn expose_secret(&self) -> &str {
        self.0.expose_secret()
    }
}

impl From<String> for ApiKey {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ApiKey {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<SecretString> for ApiKey {
    fn from(value: SecretString) -> Self {
        Self(value)
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ApiKey")
            .field(&format_args!("{REDACTED}"))
            .finish()
    }
}

impl fmt::Display for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Scrubs known secret values from text.
///
/// Add every key the session resolves, then pass outgoing text through
/// [`Redactor::redact`]. Each occurrence of a known value becomes
/// [`REDACTED`]. Longer values are replaced first, so a secret that contains
/// another is still scrubbed whole. Blank values are ignored, because
/// replacing an empty string would rewrite every position in the text.
///
/// ```
/// use verona_credentials::secret::{ApiKey, Redactor};
///
/// let mut redactor = Redactor::new();
/// redactor.insert(&ApiKey::new("sk-live-123"));
/// assert_eq!(
///     redactor.redact("Authorization: Bearer sk-live-123"),
///     "Authorization: Bearer [REDACTED]",
/// );
/// ```
#[derive(Clone, Default)]
pub struct Redactor {
    /// Known values, longest first, without duplicates.
    secrets: Vec<SecretString>,
}

impl Redactor {
    /// Creates a redactor that knows no secrets.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a key's value to the set that [`Redactor::redact`] scrubs.
    ///
    /// Blank keys and values already known are ignored.
    pub fn insert(&mut self, key: &ApiKey) {
        self.insert_value(key.expose_secret());
    }

    /// Adds a raw secret value, such as a token that is not an [`ApiKey`].
    ///
    /// Blank values and values already known are ignored.
    pub fn insert_value(&mut self, value: &str) {
        if value.trim().is_empty() || self.secrets.iter().any(|s| s.expose_secret() == value) {
            return;
        }
        let at = self
            .secrets
            .iter()
            .position(|s| s.expose_secret().len() < value.len())
            .unwrap_or(self.secrets.len());
        self.secrets.insert(at, SecretString::from(value));
    }

    /// Returns the number of distinct secret values this redactor knows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.secrets.len()
    }

    /// Returns `true` if this redactor knows no secret values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    /// Returns `text` with every known secret value replaced by [`REDACTED`].
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.secrets {
            let value = secret.expose_secret();
            if out.contains(value) {
                out = out.replace(value, REDACTED);
            }
        }
        out
    }
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl<'a> Extend<&'a ApiKey> for Redactor {
    fn extend<I: IntoIterator<Item = &'a ApiKey>>(&mut self, iter: I) {
        for key in iter {
            self.insert(key);
        }
    }
}

/// Returns `text` with each of `keys` replaced by [`REDACTED`].
///
/// A one-off form of [`Redactor::redact`].
#[must_use]
pub fn redact<'a>(text: &str, keys: impl IntoIterator<Item = &'a ApiKey>) -> String {
    let mut redactor = Redactor::new();
    redactor.extend(keys);
    redactor.redact(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prints_redaction_marker() {
        let key = ApiKey::new("sk-ant-secret");
        let debug = format!("{key:?}");
        assert_eq!(debug, "ApiKey([REDACTED])");
        assert!(!debug.contains("sk-ant-secret"));
        assert_eq!(format!("{key:#?}"), "ApiKey(\n    [REDACTED],\n)");
    }

    #[test]
    fn display_prints_redaction_marker() {
        let key = ApiKey::new("sk-ant-secret");
        assert_eq!(key.to_string(), REDACTED);
        assert_eq!(format!("{key:>20}"), REDACTED);
    }

    #[test]
    fn containing_struct_debug_stays_redacted() {
        #[derive(Debug)]
        #[expect(dead_code, reason = "only the derived Debug reads the field")]
        struct Holder {
            key: ApiKey,
        }
        let holder = Holder {
            key: ApiKey::new("sk-ant-secret"),
        };
        assert_eq!(format!("{holder:?}"), "Holder { key: ApiKey([REDACTED]) }");
    }

    #[test]
    fn expose_returns_value() {
        let key = ApiKey::from("abc".to_owned());
        assert_eq!(key.expose_secret(), "abc");
        assert_eq!(key.clone().expose_secret(), "abc");
    }

    #[test]
    fn blank_detection() {
        assert!(ApiKey::new("").is_blank());
        assert!(ApiKey::new(" \n\t").is_blank());
        assert!(!ApiKey::new("k").is_blank());
    }

    #[test]
    fn redactor_scrubs_every_occurrence() {
        let mut redactor = Redactor::new();
        redactor.insert(&ApiKey::new("s3cret"));
        assert_eq!(
            redactor.redact("a s3cret and s3cret again"),
            "a [REDACTED] and [REDACTED] again"
        );
        assert_eq!(redactor.redact("nothing here"), "nothing here");
    }

    #[test]
    fn redactor_replaces_longer_values_first() {
        let mut redactor = Redactor::new();
        redactor.insert(&ApiKey::new("abc"));
        redactor.insert(&ApiKey::new("abcdef"));
        assert_eq!(
            redactor.redact("x abcdef y abc"),
            "x [REDACTED] y [REDACTED]"
        );
    }

    #[test]
    fn redactor_ignores_blank_and_duplicate_values() {
        let mut redactor = Redactor::new();
        redactor.insert(&ApiKey::new(""));
        redactor.insert(&ApiKey::new("  "));
        assert!(redactor.is_empty());
        redactor.insert_value("dup");
        redactor.insert_value("dup");
        assert_eq!(redactor.len(), 1);
        assert_eq!(redactor.redact("a b"), "a b");
    }

    #[test]
    fn redactor_debug_hides_values() {
        let mut redactor = Redactor::new();
        redactor.insert_value("hidden-value");
        let debug = format!("{redactor:?}");
        assert_eq!(debug, "Redactor { secrets: 1 }");
    }

    #[test]
    fn redact_helper() {
        let keys = [ApiKey::new("one"), ApiKey::new("two")];
        assert_eq!(
            redact("one two three", &keys),
            "[REDACTED] [REDACTED] three"
        );
    }
}
