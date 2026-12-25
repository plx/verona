//! Typed privacy at the logging boundary (#1055–#1058).
//!
//! A type opts in by choosing a [policy] and writing its approved representation.
//! A request for more disclosure must be legal for that exact type. The caller
//! cannot obtain the writers or turn a denied request into a printable value.
//! Credentials and raw content stay outside this interface.
//! [`render_as!`] applies an explicit request to one value (#1059).
//! [`span!`] binds checked fields and later updates to an interval (#1063).
//!
//! [`render`] takes an explicit [`Context`]. [`current`] reads the strict
//! fallback until startup completes. A host can call [`install_strict`]
//! independently of subscriber setup.
//! Implementations are trusted to use [`Visible::child`] for descendants.
//! The writer can stop further visits but cannot interrupt arbitrary code
//! inside a hook.
//!
//! # Correlation
//!
//! A tag reveals equality and frequency across **all sessions in a process**.
//! Someone who can supply matching inputs may identify the value. Never tag
//! credentials, raw content or small vocabularies. Tags are unsuitable for
//! authorization, uniqueness or durable identity. Restarting, including
//! resuming a session in a new process, generates a fresh key.
//!
//! Start a fresh executable before logging from a fork or cloned image.
//! A changed process ID disables inherited tags, but a restored image can
//! retain both the key and the original ID. No isolation is guaranteed there.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]
#![doc = include_str!("../README.md")]

// The derive resolves to the same absolute path in this crate and its doctests.
extern crate self as verona_log;

mod context;
mod correlation;
mod emit;
#[cfg(feature = "http")]
mod http;
mod labels;
#[cfg(feature = "model-ids")]
mod model_ids;
pub mod policy;
mod render;
mod scalar;
mod span;
mod standard;
#[cfg(feature = "uuid")]
mod uuid;
mod vocabulary;

#[cfg(any(test, feature = "test-support"))]
pub use context::TestContext;
pub use context::{AlreadyInstalled, Context, current, install_strict, take_correlation_warning};
pub use labels::{ModelLabel, ModelLabels, ProviderLabel};
pub use render::{Visible, render};
pub use span::{Late, Span};
pub use verona_log_macros::Loggable;

use std::fmt;

use policy::Policy;

/// A successful write, or a refusal to use even partial output.
pub type RenderResult = fmt::Result;

/// An opted-in representation. Implementations are trusted code.
///
/// No formatting, serialization or dereference trait opts a type in.
/// Choose a policy for the entire value, including any structural information
/// its representation reveals.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no approved logging representation",
    note = "omit this value or supply a reviewed Loggable summary"
)]
pub trait Loggable {
    /// The declared visibility and fallback, checked against this type.
    type Policy: Policy<Self>;

    /// Write approved content. The renderer grants this writer only when visible.
    ///
    /// # Errors
    /// Propagate a failed write so the renderer can discard the value.
    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult;
}

/// A type-wide sentinel, independent of the value.
pub trait Placeholder: Loggable<Policy: policy::PlaceholderPolicy> {
    /// Fixed text for a hidden value. It must not be a plausible real value.
    const PLACEHOLDER: &'static str;
}

/// An explicit identity for equality within one execution.
///
/// Implementations must distinguish issuers and encode every semantic
/// component separately. Never use this for credentials or raw content.
/// Plain strings cannot gain an identity through a reasoned request.
///
/// ```
/// use verona_log::{Loggable, policy::{Correlate, Mask, Permits, Request, Sensitive, WithReason}};
/// fn checked<T: Loggable + ?Sized, R>() where T::Policy: Permits<T, R> {}
/// checked::<str, Request<Sensitive, Mask, WithReason>>();
/// ```
///
/// ```compile_fail,E0277
/// use verona_log::{Loggable, policy::{Correlate, Mask, Permits, Request, Sensitive, WithReason}};
/// fn checked<T: Loggable + ?Sized, R>() where T::Policy: Permits<T, R> {}
/// checked::<str, Request<Sensitive, Correlate, WithReason>>();
/// ```
pub trait CorrelationInput: Loggable<Policy: policy::EncodingPolicy> {
    /// A reviewed namespace ending in `/v` and a positive decimal version
    /// without leading zeros, e.g. `verona/provider-request/v1`. Limit it to
    /// 1 KiB without whitespace or controls. Change the version if the
    /// identity or encoding changes.
    const DOMAIN: &'static str;

    /// Feed at least one component in canonical order. Preserve exact bytes
    /// unless the type defines normalization. Include the issuer if IDs are
    /// unique only within that issuer.
    ///
    /// # Errors
    /// Propagate encoder and writer failures. Never use a prefix as an ID.
    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult;
}

/// A write-only destination for individually framed identity components.
/// Components together have a 1 KiB budget including eight bytes per length.
pub struct CorrelationWriter<'a> {
    sink: &'a mut dyn FnMut(&[u8]) -> RenderResult,
    // None is sticky. A hook cannot recover a prefix by ignoring an error.
    used: Option<usize>,
}

const INPUT_BYTES: usize = 1024;

impl CorrelationWriter<'_> {
    /// Submit one complete component, including an empty one.
    ///
    /// # Errors
    /// Returns an error if the component cannot be accepted in full.
    pub fn component(&mut self, bytes: &[u8]) -> RenderResult {
        // Charge the length frame even for an empty component.
        let used = self
            .used
            .take()
            .and_then(|n| n.checked_add(size_of::<u64>()))
            .and_then(|n| n.checked_add(bytes.len()))
            .filter(|&n| n <= INPUT_BYTES)
            .ok_or(fmt::Error)?;
        (self.sink)(bytes)?;
        self.used = Some(used);
        Ok(())
    }
}

impl fmt::Debug for CorrelationWriter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CorrelationWriter").finish_non_exhaustive()
    }
}

mod number;
pub use number::{Float, Integer, Numeric, Primitive};

/// Define a borrowed view that logs only the named projections.
///
/// The source needs no `Loggable` implementation. The view borrows it
/// through `new`. Each extraction runs under the same visit and size
/// limits as a derived child and has its own policy.
///
/// ```
/// use verona_log::{Context, log_view, render};
/// log_view! {
///     struct Length<'a>(&'a std::io::Cursor<Vec<u8>>);
///     fields(cursor) { bytes = cursor.get_ref().len() }
/// }
/// let data = std::io::Cursor::new(vec![1, 2, 3]);
/// assert_eq!(render(&Context::strict(), &Length::new(&data)), "Length { bytes: 3 }");
/// ```
#[macro_export]
macro_rules! log_view {
    ($($input:tt)*) => { $crate::__private::log_view! { $crate $($input)* } };
}

/// Render one value under a checked request without dispatch.
///
/// Use `private!` to restrict a value or `sensitive!` to mask it even under
/// development disclosure. `fallback!` changes only the hidden strategy.
/// A `public!` promotion needs a nonblank literal reason and can disclose in
/// release builds. A sensitive value cannot be promoted.
///
/// ```
/// use verona_log::{Context, render_as};
/// let context = Context::strict();
/// let mode = "tcp";
/// assert_eq!(render_as!(context, public!(mode, "Only tcp or unix")), "tcp");
/// assert_eq!(render_as!(context, sensitive!(42)), "[REDACTED]");
/// ```
#[macro_export]
macro_rules! render_as {
    ($($input:tt)*) => { $crate::__private::render_as!($crate $($input)*) };
}

/// Render one literal message in tests, without an event or subscriber.
///
/// Bind each name explicitly. Double braces produce literal braces.
/// Visible numbers accept widths 1–64, optional zero padding, integer
/// bases `b o x X` with optional `#` or fractional precision 0–16.
/// Repeated slots present the same owned projection.
///
/// ```
/// use verona_log::{Context, render_message};
/// let n = 42_u16;
/// assert_eq!(render_message!(Context::strict(), "{n} ({n:04X})", n), "42 (002A)");
/// ```
#[cfg(feature = "test-support")]
#[macro_export]
macro_rules! render_message {
    ($($input:tt)*) => { $crate::__private::render_message!($crate $($input)*) };
}

/// Expansion support. Use the public facade macros.
#[doc(hidden)]
pub mod __private {
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    pub use crate::context::install_for_cli;
    pub use crate::{
        emit::{Field, check_target, field},
        number::{Number, number},
        policy::transparent::{
            AccessToken, Axes, Declared, Fallback, Inner, Level, NewStrategy, Replacement, Through,
        },
        render::{Child, Message, text},
        span::{Exact, late, with_parent, wrap_span},
    };
    pub mod log {
        pub use ::log::{Level, log, log_enabled};
    }
    pub mod tracing {
        pub use ::tracing::{Level, field::Empty};

        // Import only the macro namespaces. Both native names also name
        // modules, one of which would expose the unrestricted Span type.
        mod macros {
            pub use ::tracing::{event, span};
        }
        pub use macros::*;
        pub mod event {}
        pub mod span {}
    }
    #[cfg(feature = "test-support")]
    pub use verona_log_macros::render_message;
    pub use verona_log_macros::{event, log, log_view, render_as, span};
}
#[cfg(test)]
mod tests {
    use std::fmt;

    use super::{CorrelationWriter, INPUT_BYTES};

    #[test]
    fn a_component_is_accepted_in_full_or_invalidates_the_stream() {
        let mut chunks = Vec::new();
        let mut sink = |bytes: &[u8]| {
            chunks.push(bytes.len());
            Ok(())
        };
        let mut input = CorrelationWriter {
            sink: &mut sink,
            used: Some(0),
        };
        input.component(b"").unwrap();
        input.component(&[0; INPUT_BYTES - 16]).unwrap();
        assert!(input.component(b"").is_err());
        assert!(input.used.is_none());
        assert_eq!(chunks, [0, INPUT_BYTES - 16]);
    }

    #[test]
    fn neither_a_large_component_nor_a_sink_failure_can_be_ignored() {
        let mut writes = 0;
        let mut fail = |_: &[u8]| {
            writes += 1;
            Err(fmt::Error)
        };
        for first in [&[0; INPUT_BYTES][..], b"x"] {
            let mut input = CorrelationWriter {
                sink: &mut fail,
                used: Some(0),
            };
            assert!(input.component(first).is_err());
            assert!(input.component(b"").is_err());
            assert!(input.used.is_none());
            assert_eq!(format!("{input:?}"), "CorrelationWriter { .. }");
        }
        assert_eq!(writes, 1);
    }
}
