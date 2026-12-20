//! Immutable logging privacy and key installation for one process (#1056, #1057, #1064).

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::correlation::ExecutionKey;

static INSTALLED: OnceLock<Context> = OnceLock::new();
static FALLBACK: Context = Context::strict();

/// The privacy settings used for a projection.
pub struct Context {
    disclosure: Disclosure,
    key: Option<ExecutionKey>,
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("disclosure", &self.disclosure)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum Disclosure {
    Strict,
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    Development,
}

impl Context {
    /// A local context that hides private and sensitive values without a key.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            disclosure: Disclosure::Strict,
            key: None,
        }
    }

    pub(crate) const fn key(&self) -> Option<&ExecutionKey> {
        self.key.as_ref()
    }

    pub(crate) const fn reveals_private(&self) -> bool {
        match self.disclosure {
            Disclosure::Strict => false,
            #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
            Disclosure::Development => true,
        }
    }
}

/// The installed context, or a strict fallback before installation completes.
/// Reading the fallback leaves the installation slot available.
#[must_use]
pub fn current() -> &'static Context {
    INSTALLED.get().unwrap_or(&FALLBACK)
}

/// Another caller already installed the process context.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("the logging privacy context is already installed")]
pub struct AlreadyInstalled;

/// Install strict privacy for the process, independently of any subscriber.
/// Ask the OS for a key once. On failure the installation still succeeds,
/// with masks in place of tags. See [`take_correlation_warning`].
///
/// # Errors
/// Returns [`AlreadyInstalled`] if an earlier or concurrent installation won.
/// The installed context is never replaced.
pub fn install_strict() -> Result<(), AlreadyInstalled> {
    install(getrandom::fill)
}

fn install(
    fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<(), AlreadyInstalled> {
    install_with(fill, || Ok(Disclosure::Strict))
}

/// Startup seam for verona-telemetry's interactive CLI path only.
/// Telemetry checks the terminal, sink and dispatcher. Only the winning
/// caller reads the raw opt-in, installs its subscriber and, if requested,
/// delivers the fixed warning. Reads during setup see strict privacy.
/// Do not recursively install.
///
/// # Errors
/// A losing installer returns `AlreadyInstalled` without running `setup`.
/// On setup or warning error, lock in strict privacy and propagate the error.
#[cfg(all(debug_assertions, feature = "dev-disclosure"))]
pub fn install_for_cli<E: From<AlreadyInstalled>>(
    opt_in: impl FnOnce() -> Option<std::ffi::OsString>,
    setup: impl FnOnce() -> Result<(), E>,
    warn: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    install_with(getrandom::fill, || {
        let requested = opt_in().is_some_and(|value| value == "1");
        setup()?;
        if requested {
            warn()?;
            Ok(Disclosure::Development)
        } else {
            Ok(Disclosure::Strict)
        }
    })
}

fn install_with<E: From<AlreadyInstalled>>(
    fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>,
    setup: impl FnOnce() -> Result<Disclosure, E>,
) -> Result<(), E> {
    let mut outcome = None;
    INSTALLED.get_or_init(|| {
        let key = ExecutionKey::generate(fill);
        let disclosure = match setup() {
            Ok(ready) => {
                outcome = Some(Ok(()));
                ready
            }
            Err(error) => {
                outcome = Some(Err(error));
                Disclosure::Strict
            }
        };
        Context { disclosure, key }
    });
    outcome.unwrap_or_else(|| Err(AlreadyInstalled.into()))
}

/// Let a host report degraded initialization once, outside the renderer.
/// No warning is available before installation or after successful key creation.
#[must_use]
pub fn take_correlation_warning() -> Option<&'static str> {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    (INSTALLED.get()?.key.is_none() && !REPORTED.swap(true, Ordering::Relaxed))
        .then_some("Log correlation unavailable. Identifiers will be masked.")
}

/// Local contexts for rendering tests. These cannot be installed globally.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub enum TestContext {}

#[cfg(any(test, feature = "test-support"))]
impl TestContext {
    /// Simulate strict privacy without accessing the process context.
    #[must_use]
    pub const fn strict() -> Context {
        Context::strict()
    }

    /// Use a synthetic key for local, repeatable projections.
    #[must_use]
    pub fn strict_with_key(key: [u8; 32]) -> Context {
        Context {
            key: Some(ExecutionKey::fixed(key)),
            ..Self::strict()
        }
    }

    /// Simulate private disclosure for this context alone.
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    #[must_use]
    pub const fn development() -> Context {
        Context {
            disclosure: Disclosure::Development,
            key: None,
        }
    }

    /// Simulate private disclosure with a synthetic key for this context only.
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    #[must_use]
    pub fn development_with_key(key: [u8; 32]) -> Context {
        Context {
            disclosure: Disclosure::Development,
            ..Self::strict_with_key(key)
        }
    }
}

#[cfg(test)]
mod tests;
