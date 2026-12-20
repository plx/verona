//! Format an approved scalar at its original width (#1059).

use std::{fmt, marker::PhantomData};

use verona_types::secret::REDACTED;

use crate::{
    Context, Loggable,
    policy::Permits,
    render::{Projected, project},
    scalar::Scalar,
};

/// An explicit promise that the visible representation is one native number.
///
/// Implement this only after reviewing the type's `Loggable` implementation.
/// It must delegate its entire visible write to a value of `Primitive`.
/// A different scalar or extra text invalidates the numeric projection.
/// Formatting traits on the original type confer no permissions.
///
/// ```
/// use verona_log::{Loggable, Numeric, RenderResult, Visible, policy::{Public, Rules}};
/// struct Status(u16);
/// impl Loggable for Status {
///     type Policy = Rules<Public>;
///     fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
///         self.0.write_visible(out)
///     }
/// }
/// impl Numeric for Status {
///     type Primitive = u16;
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no approved numeric logging projection",
    note = "remove the numeric directive or use a reviewed Numeric value"
)]
pub trait Numeric: Loggable {
    /// Exact scalar type written by `Loggable::write_visible`.
    type Primitive: Primitive;
}

/// The sealed set of primitive numeric logging representations.
pub trait Primitive: sealed::Extract + Copy + fmt::Display {}

/// A projection eligible for integer bases.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an integer logging projection",
    note = "remove the base or use an integer"
)]
pub trait Integer: Primitive + fmt::Binary + fmt::Octal + fmt::LowerHex + fmt::UpperHex {}

/// A projection eligible for fractional precision.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a floating-point logging projection",
    note = "remove the precision or use a float"
)]
pub trait Float: Primitive {}

impl<T: Numeric + ?Sized> Numeric for &T {
    type Primitive = T::Primitive;
}

impl<T: Numeric + ?Sized> Numeric for &mut T {
    type Primitive = T::Primitive;
}

mod sealed {
    use super::Number;

    #[expect(
        unnameable_types,
        reason = "seal numeric extraction to approved primitives"
    )]
    pub trait Extract: Sized {
        fn extract(slot: &Number<Self>) -> Option<Self>;
    }
}

macro_rules! numbers {
    ($kind:ident, $($variant:ident($ty:ty)),+ $(,)?) => {$(
        impl sealed::Extract for $ty {
            fn extract(slot: &Number<Self>) -> Option<Self> {
                if let Projected::Scalar(Scalar::$variant(n)) = slot.projection {
                    Some(n)
                } else {
                    None
                }
            }
        }
        impl Primitive for $ty {}
        impl $kind for $ty {}
        impl Numeric for $ty {
            type Primitive = Self;
        }
    )+};
}

numbers!(
    Integer,
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    Isize(isize),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    Usize(usize)
);
numbers!(Float, F32(f32), F64(f64));

/// Owned result for numeric slots. Only the checked projector constructs it.
pub struct Number<P> {
    projection: Projected,
    primitive: PhantomData<P>,
}

impl<P> fmt::Debug for Number<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Number").finish_non_exhaustive()
    }
}

/// Check the exact type before treating its projection as a number.
#[must_use]
pub fn number<T: Numeric + ?Sized, R>(context: &Context, value: &T) -> Number<T::Primitive>
where
    T::Policy: Permits<T, R>,
{
    Number {
        projection: project::<T, R>(context, value),
        primitive: PhantomData,
    }
}

impl<P> Number<P> {
    /// Check the base even if the policy hides this value.
    #[must_use]
    pub fn integer(&self) -> &Self
    where
        P: Integer,
    {
        self
    }

    /// Check the precision even if the policy hides this value.
    #[must_use]
    pub fn float(&self) -> &Self
    where
        P: Float,
    {
        self
    }

    fn replacement(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // write_str bypasses padding and precision. A broken Numeric
        // implementation must never fall back to a different projection.
        match &self.projection {
            Projected::Replacement(text) => f.write_str(text),
            Projected::Text(_) | Projected::Scalar(_) => f.write_str(REDACTED),
        }
    }
}

macro_rules! formats {
    ($bound:ident, $($format:ident),+) => {$(
        impl<P: $bound> fmt::$format for Number<P> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                if let Some(n) = P::extract(self) {
                    fmt::$format::fmt(&n, f)
                } else {
                    self.replacement(f)
                }
            }
        }
    )+};
}

formats!(Primitive, Display);
formats!(Integer, Binary, Octal, LowerHex, UpperHex);
