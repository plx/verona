//! Scrub known secret values from outgoing text (#54).

use std::fmt;

use secrecy::SecretString;
use verona_types::secret::{ExposeSecret, REDACTED, Secret};

/// Scrubs known secret values from text.
///
/// Add every key the session resolves, then pass outgoing text through
/// [`Redactor::redact`]. Each occurrence of a known value becomes
/// [`REDACTED`]. Longer values are replaced first, so a secret that contains
/// another is still scrubbed whole. Blank values are ignored, because
/// replacing an empty string would rewrite every position in the text.
///
/// ```
/// use verona_credentials::secret::Redactor;
/// use verona_types::secret::Secret;
///
/// let mut redactor = Redactor::new();
/// redactor.insert(&Secret::new("sk-live-123"));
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
    pub fn insert(&mut self, key: &Secret) {
        self.insert_value(key.expose_secret());
    }

    /// Adds a raw secret value, such as a token that is not a [`Secret`].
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

impl<'a> Extend<&'a Secret> for Redactor {
    fn extend<I: IntoIterator<Item = &'a Secret>>(&mut self, iter: I) {
        for key in iter {
            self.insert(key);
        }
    }
}

/// Returns `text` with each of `keys` replaced by [`REDACTED`].
///
/// A one-off form of [`Redactor::redact`].
#[must_use]
pub fn redact<'a>(text: &str, keys: impl IntoIterator<Item = &'a Secret>) -> String {
    let mut redactor = Redactor::new();
    redactor.extend(keys);
    redactor.redact(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redactor_scrubs_every_occurrence() {
        let mut redactor = Redactor::new();
        redactor.insert(&Secret::new("s3cret"));
        assert_eq!(
            redactor.redact("a s3cret and s3cret again"),
            "a [REDACTED] and [REDACTED] again"
        );
        assert_eq!(redactor.redact("nothing here"), "nothing here");
    }

    #[test]
    fn redactor_replaces_longer_values_first() {
        let mut redactor = Redactor::new();
        redactor.insert(&Secret::new("abc"));
        redactor.insert(&Secret::new("abcdef"));
        assert_eq!(
            redactor.redact("x abcdef y abc"),
            "x [REDACTED] y [REDACTED]"
        );
    }

    #[test]
    fn redactor_ignores_blank_and_duplicate_values() {
        let mut redactor = Redactor::new();
        redactor.insert(&Secret::new(""));
        redactor.insert(&Secret::new("  "));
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
        let keys = [Secret::new("one"), Secret::new("two")];
        assert_eq!(
            redact("one two three", &keys),
            "[REDACTED] [REDACTED] three"
        );
    }
}
