//! Immutable logging privacy for one process (#1056).

use std::sync::OnceLock;

static INSTALLED: OnceLock<Context> = OnceLock::new();
static FALLBACK: Context = Context::strict();

/// The privacy settings used for a projection.
#[derive(Debug)]
pub struct Context {
    disclosure: Disclosure,
}

#[derive(Debug)]
enum Disclosure {
    Strict,
    #[cfg(all(
        debug_assertions,
        feature = "dev-disclosure",
        any(test, feature = "test-support")
    ))]
    Development,
}

impl Context {
    /// A local context that hides private and sensitive values.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            disclosure: Disclosure::Strict,
        }
    }

    pub(crate) const fn reveals_private(&self) -> bool {
        match self.disclosure {
            Disclosure::Strict => false,
            #[cfg(all(
                debug_assertions,
                feature = "dev-disclosure",
                any(test, feature = "test-support")
            ))]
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
///
/// # Errors
/// Returns [`AlreadyInstalled`] if an earlier or concurrent installation won.
/// The installed context is never replaced.
pub fn install_strict() -> Result<(), AlreadyInstalled> {
    INSTALLED
        .set(Context::strict())
        .map_err(|_| AlreadyInstalled)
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

    /// Simulate private disclosure for this context alone.
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    #[must_use]
    pub const fn development() -> Context {
        Context {
            disclosure: Disclosure::Development,
        }
    }
}
