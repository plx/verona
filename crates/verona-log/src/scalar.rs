//! Native scalar projections and default sequence policies (#1056, #1058).

use std::fmt;

use crate::{
    Loggable, RenderResult, Visible,
    policy::{Mask, Private, Public, Rules, Sensitive},
};

// Keep the primitive's type until presentation. Widening -1i8 changes its
// hexadecimal spelling and widening an f32 can add decimal digits.
macro_rules! scalars {
    ($($variant:ident($ty:ty $(, $buffer:ty)?)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug)]
        pub(crate) enum Scalar {
            $($variant($ty),)+
        }

        impl Scalar {
            // Lend only the already approved primitive to tracing (#1062).
            pub(crate) fn native(&self) -> &dyn tracing::field::Value {
                match self {
                    $(Self::$variant(value) => value,)+
                }
            }
        }

        impl fmt::Display for Scalar {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(Self::$variant(value) => fmt::Display::fmt(value, f),)+
                }
            }
        }

        $(
            impl Loggable for $ty {
                type Policy = Rules<Public, Mask $(, $buffer)?>;

                fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                    out.scalar(Scalar::$variant(*self))
                }
            }
        )+
    };
}

scalars! {
    Bool(bool),
    I8(i8, Sensitive),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    Isize(isize),
    U8(u8, Sensitive),
    U16(u16, Sensitive),
    U32(u32),
    U64(u64),
    U128(u128),
    Usize(usize),
    F32(f32),
    F64(f64),
}

impl Loggable for () {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text("()")
    }
}

impl Loggable for str {
    type Policy = Rules<Private>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.string(self)
    }
}

impl Loggable for String {
    type Policy = Rules<Private>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.string(self)
    }
}

impl Loggable for char {
    type Policy = Rules<Private, Mask, Sensitive>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.character(*self)
    }
}

#[cfg(test)]
mod tests {
    use super::Scalar;
    use crate::{
        Context,
        policy::{Inherit, Mask, Public, Request, SensitiveMask, WithReason},
        render,
        render::{Projected, project},
    };
    use verona_types::secret::REDACTED;

    #[test]
    fn booleans_and_integers_keep_their_native_types() {
        let ctx = Context::strict();
        macro_rules! check {
            ($variant:ident, $value:expr) => {{
                let value = $value;
                assert!(matches!(
                    project::<_, Inherit>(&ctx, &value),
                    Projected::Scalar(Scalar::$variant(n)) if n == value
                ));
                assert_eq!(render(&ctx, &value), value.to_string());
            }};
        }

        check!(Bool, true);
        check!(Bool, false);
        check!(I8, i8::MIN);
        check!(I16, i16::MIN);
        check!(I32, i32::MIN);
        check!(I64, i64::MIN);
        check!(I128, i128::MIN);
        check!(Isize, isize::MIN);
        check!(U8, u8::MAX);
        check!(U16, u16::MAX);
        check!(U32, u32::MAX);
        check!(U64, u64::MAX);
        check!(U128, u128::MAX);
        check!(Usize, usize::MAX);
        assert_eq!(render(&ctx, &()), "()");
    }

    #[test]
    fn borrowing_preserves_signed_width_and_masking_replaces_the_scalar() {
        let ctx = Context::strict();
        let borrowed = &-1_i8;
        let Projected::Scalar(Scalar::I8(n)) = project::<_, Inherit>(&ctx, &borrowed) else {
            panic!("expected a signed byte");
        };
        assert_eq!(format!("{n:x}"), "ff");
        assert!(matches!(
            project::<_, SensitiveMask>(&ctx, &borrowed),
            Projected::Replacement(text) if text == REDACTED
        ));
    }

    #[test]
    fn floats_keep_precision_signed_zero_and_nonfinite_values() {
        let ctx = Context::strict();
        for value in [1.2_f32, -0.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            assert!(matches!(
                project::<_, Inherit>(&ctx, &value),
                Projected::Scalar(Scalar::F32(n)) if n.to_bits() == value.to_bits()
            ));
            assert_eq!(render(&ctx, &value), value.to_string());
        }
        for value in [1.2_f64, -0.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert!(matches!(
                project::<_, Inherit>(&ctx, &value),
                Projected::Scalar(Scalar::F64(n)) if n.to_bits() == value.to_bits()
            ));
            assert_eq!(render(&ctx, &value), value.to_string());
        }
    }

    #[test]
    fn private_text_stays_distinct_from_a_replacement_even_when_bytes_match() {
        type Disclosed = Request<Public, Mask, WithReason>;
        let ctx = Context::strict();
        for text in ["", "sample", REDACTED] {
            let owned = text.to_owned();
            assert!(matches!(
                project::<_, Inherit>(&ctx, &text),
                Projected::Replacement(value) if value == REDACTED
            ));
            assert!(matches!(
                project::<_, Inherit>(&ctx, &owned),
                Projected::Replacement(value) if value == REDACTED
            ));
            assert!(matches!(
                project::<_, Disclosed>(&ctx, text),
                Projected::Text(value) if value == text
            ));
            assert!(matches!(
                project::<_, Disclosed>(&ctx, &owned),
                Projected::Text(value) if value == text
            ));
        }
        assert_eq!(render(&ctx, &'λ'), REDACTED);
        assert!(matches!(
            project::<_, Disclosed>(&ctx, &'λ'),
            Projected::Text(value) if value == "λ"
        ));
    }
}
