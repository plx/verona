//! Typed privacy at the logging boundary (#1055).
//!
//! A type opts in by choosing a [policy] and writing its approved representation.
//! A request for more disclosure must be legal for that exact type. The caller
//! cannot obtain the writers or turn a denied request into a printable value.
//! Credentials and raw content stay outside this interface.

pub mod policy;

use std::fmt;

use policy::{Forward, Policy};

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
pub trait Placeholder: Loggable {
    /// Fixed text for a hidden value. It must not be a plausible real value.
    const PLACEHOLDER: &'static str;
}

/// An explicit identity for equality within one execution.
///
/// Implementations must distinguish issuers and encode every semantic
/// component separately. Never use this for credentials or raw content.
pub trait CorrelationInput: Loggable {
    /// A stable, reviewed, versioned namespace for these components.
    const DOMAIN: &'static str;

    /// Feed the canonical components in order.
    ///
    /// # Errors
    /// Propagate encoder and writer failures. Never use a prefix as an ID.
    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult;
}

/// A write-only destination for one approved value.
pub struct Visible<'a>(&'a mut dyn fmt::Write);

impl Visible<'_> {
    /// Write approved text.
    ///
    /// # Errors
    /// Returns an error if the renderer refuses more output.
    pub fn text(&mut self, text: &str) -> RenderResult {
        self.0.write_str(text)
    }
}

/// A write-only destination for individually framed identity components.
pub struct CorrelationWriter<'a>(&'a mut dyn FnMut(&[u8]) -> RenderResult);

impl CorrelationWriter<'_> {
    /// Submit one complete component, including an empty one.
    ///
    /// # Errors
    /// Returns an error if the component cannot be accepted in full.
    pub fn component(&mut self, bytes: &[u8]) -> RenderResult {
        (self.0)(bytes)
    }
}

impl fmt::Debug for Visible<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Visible").finish_non_exhaustive()
    }
}

impl fmt::Debug for CorrelationWriter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CorrelationWriter").finish_non_exhaustive()
    }
}

// Forward through these exact types only. A blanket Deref implementation
// would erase the policy of an unrelated wrapper.
macro_rules! reference {
    ($ty:ty) => {
        impl<T: Loggable + ?Sized> Loggable for $ty {
            type Policy = Forward;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                T::write_visible(self, out)
            }
        }

        impl<T: Placeholder + ?Sized> Placeholder for $ty {
            const PLACEHOLDER: &'static str = T::PLACEHOLDER;
        }

        impl<T: CorrelationInput + ?Sized> CorrelationInput for $ty {
            const DOMAIN: &'static str = T::DOMAIN;

            fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
                T::encode(self, input)
            }
        }
    };
}

reference!(&T);
reference!(&mut T);
