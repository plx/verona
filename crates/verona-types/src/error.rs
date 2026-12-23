//! [`ErrorChain`], which shows an error with its causes, and
//! [`ForeignError`], which stops a dependency's error from showing a cause
//! twice.
//!
//! Owned by #739: Stop printing error causes twice, and #938: Print a
//! third-party error's cause once.
//!
//! An error's message describes only its own layer and leaves out the error
//! that `source()` returns (`AGENTS.md`, "Working agreement"). Its
//! `Display` alone therefore drops the cause. [`ErrorChain`] writes the
//! whole chain, as anyhow's alternate format `{:#}` does for an
//! `anyhow::Error`, for every place where an error becomes text without
//! anyhow. The standard library's `std::error::Report` would do this too,
//! but it is not stable.
//!
//! Some dependencies do not follow that rule. They write a cause into the
//! message and also return it from `source()`, so every way of printing the
//! chain shows it twice. [`ForeignError`] wraps such an error where it enters
//! the workspace.
//!
//! # Rules
//!
//! - Keep the text that anyhow's `{:#}` writes: the error's message, then
//!   each `source()` in turn, joined by `": "`. The tests below fix it.
//! - [`ForeignError`] leaves out a cause only if the message has the cause's
//!   whole text. A chain never loses text that only a cause has.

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

/// A dependency's error that can write a cause into its own message and
/// also return that cause from `source()`.
///
/// The message is the dependency's. `source()` skips each cause whose whole
/// text the message already has, and returns the first one with something to
/// add. That one is shown whole, even where it repeats part of the message,
/// and its own causes follow it as they are. The check compares text because
/// a dependency can hide which case it is in, as
/// `tracing_subscriber::filter::ParseError` does.
///
/// Hold a dependency's error in this type only if it repeats a cause like
/// that. Any other error is a `#[source]` as it is. [`get_ref`](Self::get_ref)
/// returns the dependency's error, with the causes that `source()` skips.
///
/// # Examples
///
/// ```
/// use verona_types::error::{ErrorChain, ForeignError};
///
/// // As a dependency might define it.
/// #[derive(Debug, thiserror::Error)]
/// #[error("cannot run the query: {0}")]
/// struct QueryError(#[from] std::num::ParseIntError);
///
/// let error = QueryError::from("x".parse::<u8>().unwrap_err());
/// assert_eq!(
///     ErrorChain::new(&error).to_string(),
///     "cannot run the query: invalid digit found in string: invalid digit found in string"
/// );
/// assert_eq!(
///     ErrorChain::new(&ForeignError::from(error)).to_string(),
///     "cannot run the query: invalid digit found in string"
/// );
/// ```
#[derive(Debug)]
pub struct ForeignError<E>(E);

impl<E> ForeignError<E> {
    /// The dependency's error.
    #[must_use]
    pub const fn get_ref(&self) -> &E {
        &self.0
    }
}

impl<E> From<E> for ForeignError<E> {
    fn from(error: E) -> Self {
        Self(error)
    }
}

impl<E: fmt::Display> fmt::Display for ForeignError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<E: Error> Error for ForeignError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let message = self.0.to_string();
        let mut source = self.0.source();
        while let Some(error) = source
            && message.contains(&error.to_string())
        {
            source = error.source();
        }
        source
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{ErrorChain, ForeignError};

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

    /// The chain of `error` as it is, and in a [`ForeignError`].
    fn chains<E: Error>(error: E) -> [String; 2] {
        let bare = ErrorChain::new(&error).to_string();
        [
            bare,
            ErrorChain::new(&ForeignError::from(error)).to_string(),
        ]
    }

    #[test]
    fn a_foreign_error_shows_a_cause_from_its_message_once() {
        /// The ways that dependencies write a cause into a message.
        #[derive(Debug, thiserror::Error)]
        enum Repeats {
            #[error("{0}")]
            Alone(#[source] Denied),
            #[error("cannot open the file, {0}")]
            Last(#[source] Denied),
            #[error("{0} at index 3")]
            First(#[source] Denied),
        }

        for (error, bare, once) in [
            (
                Repeats::Alone(Denied),
                "permission denied: permission denied",
                "permission denied",
            ),
            (
                Repeats::Last(Denied),
                "cannot open the file, permission denied: permission denied",
                "cannot open the file, permission denied",
            ),
            (
                Repeats::First(Denied),
                "permission denied at index 3: permission denied",
                "permission denied at index 3",
            ),
        ] {
            assert_eq!(chains(error), [bare, once]);
        }
    }

    #[test]
    fn a_foreign_error_keeps_a_cause_that_its_message_leaves_out() {
        // `Load` leaves out `Read`, which leaves out `Denied`.
        let [bare, wrapped] = chains(Load::from(read()));
        assert_eq!(wrapped, bare);
        assert_eq!(
            wrapped,
            "could not load the configuration: could not read config.toml: permission denied"
        );
    }

    #[test]
    fn a_foreign_error_shows_the_first_cause_that_its_message_leaves_out() {
        /// The message has its cause, `Read`, but not the cause's cause.
        #[derive(Debug, thiserror::Error)]
        #[error("cannot start: {0}")]
        struct Start(#[source] Read);

        let error = ForeignError::from(Start(read()));
        assert!(error.source().is_some_and(<dyn Error>::is::<Denied>));
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            "cannot start: could not read config.toml: permission denied"
        );
        assert!(
            error
                .get_ref()
                .source()
                .is_some_and(<dyn Error>::is::<Read>)
        );
    }
}
