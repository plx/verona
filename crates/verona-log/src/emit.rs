//! Native events and ownership of projected fields during dispatch (#1062).
//!
//! The backend can borrow only the completed message or an approved field.
//! No source reference or user-supplied formatter crosses this boundary.

use std::{borrow::Cow, fmt};

use tracing::field::Value;
use verona_types::CONTENT_TARGET;

use crate::{
    Context, Loggable,
    policy::Permits,
    render::{Projected, project},
    scalar::Scalar,
};

/// Reserve telemetry's entire content prefix, including a module's default
/// target. The macros call this from a constant item even at disabled sites.
///
/// # Panics
/// Compilation fails for a target reserved for raw content.
#[expect(
    clippy::panic,
    reason = "the macros call this only from a constant item, where this is a compile error"
)]
pub const fn check_target(target: &str) {
    let prefix = CONTENT_TARGET.as_bytes();
    let bytes = target.as_bytes();
    // Slice::starts_with is not const on the minimum supported Rust.
    let mut index = 0;
    while index < prefix.len() {
        if index >= bytes.len() || bytes[index] != prefix[index] {
            return;
        }
        index += 1;
    }
    panic!("this target is reserved for raw content, choose another logging target");
}

/// A checked field with no remaining borrow of the source.
pub struct Field(Projected);

impl fmt::Debug for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Field").finish_non_exhaustive()
    }
}

impl Field {
    /// Lend a backend primitive for just the duration of dispatch.
    #[must_use]
    pub fn native(&self) -> &dyn Value {
        match &self.0 {
            Projected::Scalar(value) => value.native(),
            Projected::Text(text) | Projected::Replacement(Cow::Owned(text)) => text,
            Projected::Replacement(Cow::Borrowed(text)) => text,
        }
    }
}

/// Apply the same policy and budgets as a message slot, before conversion.
#[must_use]
pub fn field<T: Loggable + ?Sized, R>(context: &Context, value: &T) -> Field
where
    T::Policy: Permits<T, R>,
{
    Field(match project::<T, R>(context, value) {
        Projected::Scalar(scalar) => structured(scalar),
        other => other,
    })
}

// Both tracing's JSON event and span visitors fall back to strings for
// 128-bit integers, even for small counts. Preserve every exact integer in
// their numeric range. Nonfinite floats would otherwise turn into JSON null.
fn structured(scalar: Scalar) -> Projected {
    let number = match scalar {
        Scalar::I128(n) => i64::try_from(n)
            .map(Scalar::I64)
            .or_else(|_| u64::try_from(n).map(Scalar::U64))
            .ok(),
        Scalar::U128(n) => u64::try_from(n).ok().map(Scalar::U64),
        Scalar::F32(n) if !n.is_finite() => None,
        Scalar::F64(n) if !n.is_finite() => None,
        other => Some(other),
    };
    number.map_or_else(|| Projected::Text(scalar.to_string()), Projected::Scalar)
}

/// Record a checked event with a fixed level and a literal message.
///
/// Choose `TRACE`, `DEBUG`, `INFO`, `WARN` or `ERROR`, or use its level
/// macro. An optional literal `target:` comes first. The default is the
/// caller's module. Telemetry reserves the raw-content target prefix.
/// Target literals must be nonblank, with no control characters, format
/// codes or line breaks.
///
/// Bind slots by name before the semicolon and structured fields after it.
/// A name may occur in several slots. Supply it exactly once. Each binding
/// is evaluated in source order only if native tracing enables this site.
/// Keep required side effects outside logging expressions. An enabled
/// event can still be discarded by a later filter.
///
/// Visible counts stay numeric in tracing and JSON. For a 128-bit integer
/// use an exact signed or unsigned 64-bit value if possible, and its full
/// decimal spelling otherwise. Finite floats use `f64`. Nonfinite values
/// use `"NaN"`, `"inf"` or `"-inf"`. Text slots retain the source width
/// and precision. Hidden values always send the complete replacement.
///
/// Use [`render_as!`](crate::render_as) for the same checked modifiers
/// without dispatch. A disclosure reason is a source annotation.
/// It never enters the event.
///
/// ```
/// use verona_log as vl;
/// let attempt = 7_u32;
/// let account = "example";
/// vl::event!(target: "transport", WARN, "retry {attempt:03}", attempt;
///     delay_ms = 50_u64, sensitive!(account));
/// vl::debug!("selected {mode}", mode = public!("tcp", "Only tcp or unix"));
/// ```
#[macro_export]
macro_rules! event {
    ($($input:tt)*) => { $crate::__private::event!($crate , $($input)*) };
}

/// Record fine-grained trace information with the [event syntax](crate::event).
#[macro_export]
macro_rules! trace {
    ($($input:tt)*) => { $crate::__private::event!($crate @ TRACE $($input)*) };
}

/// Record debugging information with the [event syntax](crate::event).
#[macro_export]
macro_rules! debug {
    ($($input:tt)*) => { $crate::__private::event!($crate @ DEBUG $($input)*) };
}

/// Record an informational event with the [event syntax](crate::event).
#[macro_export]
macro_rules! info {
    ($($input:tt)*) => { $crate::__private::event!($crate @ INFO $($input)*) };
}

/// Record a warning with the [event syntax](crate::event).
#[macro_export]
macro_rules! warn {
    ($($input:tt)*) => { $crate::__private::event!($crate @ WARN $($input)*) };
}

/// Record an error with the [event syntax](crate::event).
#[macro_export]
macro_rules! error {
    ($($input:tt)*) => { $crate::__private::event!($crate @ ERROR $($input)*) };
}

/// Send one checked text record to a plain `log` host.
///
/// Use [`event!`](crate::event) for Verona tracing. This explicit adapter
/// takes the same target, level, literal and message bindings. It checks
/// the logger's level and target before evaluation and rejects fields.
/// An installed log-to-tracing bridge can forward the completed text.
///
/// ```
/// verona_log::log!(DEBUG, "status {code:04X}", code = 42_u16);
/// ```
#[macro_export]
macro_rules! log {
    ($($input:tt)*) => { $crate::__private::log!($crate $($input)*) };
}
