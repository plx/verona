//! [`ErrorChain`], which shows an error with its causes.
//!
//! Owned by #739: Stop printing error causes twice.
//!
//! An error's message describes only its own layer and leaves out the error
//! that `source()` returns (`AGENTS.md`, "Working agreement"). Its
//! `Display` alone therefore drops the cause. [`ErrorChain`] writes the
//! whole chain, as anyhow's alternate format `{:#}` does for an
//! `anyhow::Error`, for every place where an error becomes text without
//! anyhow. The standard library's `std::error::Report` would do this too,
//! but it is not stable.
//!
//! # Rules
//!
//! - Keep the text that anyhow's `{:#}` writes: the error's message, then
//!   each `source()` in turn, joined by `": "`. The tests below fix it.

use std::error::Error;
use std::fmt;

/// Displays an error and then each error that `source()` returns in turn,
/// joined by `": "`.
///
/// Use it wherever an error becomes text without anyhow's `{:#}`: a message
/// for a client, the model or the journal, a log field, or another error's
/// string field.
///
/// # Examples
///
/// ```
/// use verona_types::error::ErrorChain;
///
/// #[derive(Debug, thiserror::Error)]
/// #[error("could not read config.toml")]
/// struct ReadError {
///     source: std::io::Error,
/// }
///
/// let error = ReadError {
///     source: std::io::Error::other("permission denied"),
/// };
/// assert_eq!(error.to_string(), "could not read config.toml");
/// assert_eq!(
///     ErrorChain::new(&error).to_string(),
///     "could not read config.toml: permission denied"
/// );
/// ```
///
/// A boxed or shared error object works too:
///
/// ```
/// use verona_types::error::ErrorChain;
///
/// let error: Box<dyn std::error::Error + Send + Sync> = "timed out".into();
/// assert_eq!(format!("failed: {}", ErrorChain::new(&*error)), "failed: timed out");
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ErrorChain<'a>(&'a (dyn Error + 'a));

impl<'a> ErrorChain<'a> {
    /// Wraps `error` for display with its causes.
    #[must_use]
    pub fn new(error: &'a (dyn Error + 'a)) -> Self {
        Self(error)
    }
}

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(error) = source {
            write!(f, ": {error}")?;
            source = error.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ErrorChain;

    #[derive(Debug, thiserror::Error)]
    #[error("permission denied")]
    struct Denied;

    #[derive(Debug, thiserror::Error)]
    #[error("could not read config.toml")]
    struct Read {
        source: Denied,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("could not load the configuration")]
    struct Load(#[from] Read);

    /// A wrapper that adds nothing: it shows `Read`'s message and returns
    /// `Read`'s source.
    #[derive(Debug, thiserror::Error)]
    enum Settings {
        #[error(transparent)]
        Read(#[from] Read),
    }

    #[derive(Debug, thiserror::Error)]
    #[error("could not start the session")]
    struct Start {
        #[source]
        cause: Settings,
    }

    fn read() -> Read {
        Read { source: Denied }
    }

    #[test]
    fn an_error_without_a_source_shows_only_its_message() {
        assert_eq!(ErrorChain::new(&Denied).to_string(), "permission denied");
    }

    #[test]
    fn a_chain_of_three_shows_each_message_once_in_order() {
        let error = Load::from(read());
        assert_eq!(error.to_string(), "could not load the configuration");
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            "could not load the configuration: could not read config.toml: permission denied"
        );
    }

    #[test]
    fn a_transparent_link_shows_its_inner_message_once() {
        let error = Start {
            cause: Settings::from(read()),
        };
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            "could not start the session: could not read config.toml: permission denied"
        );
    }
}
