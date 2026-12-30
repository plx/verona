//! Money: [`Usd`], an amount of US dollars; [`UsdPerMTok`], a price in US
//! dollars per million tokens; [`MicroUsd`], a whole number of millionths of
//! a US dollar; and [`MoneyError`], the error for a number that [`Usd`] or
//! [`UsdPerMTok`] refuses.
//!
//! Owned by #787: Money and price types.
//!
//! An amount and a rate hold an `f64` that is finite and not negative.
//! Everything that builds one checks it: `new`, `TryFrom<f64>` and
//! deserializing. Both serialize as the bare number, exactly as an `f64`
//! does, so the catalogs, budgets and decision records that hold them keep
//! their bytes. A provider's wire struct keeps its `f64` and converts with
//! `new` or `TryFrom` where it is read.
//!
//! Neither has `+` or `*`. Each operation that money needs says what it
//! does when the result does not fit:
//!
//! - [`UsdPerMTok::cost`] prices a billed token count and
//!   [`Usd::checked_add`] adds two amounts. Both give `None` when the
//!   arithmetic overflows `f64`, so a cost too large to hold is unknown, as
//!   a missing price is.
//! - [`Usd::floor_micro_usd`] rounds an amount down to whole [`MicroUsd`],
//!   the unit that budgets count in, and saturates at `u64::MAX`.
//!
//! ```
//! use verona_types::{BilledTokens, MicroUsd, Usd, UsdPerMTok};
//!
//! let rate: UsdPerMTok = serde_json::from_str("3")?;
//! let cost = rate.cost(BilledTokens::new(250_000)).expect("finite");
//! assert_eq!(cost.get(), 0.75);
//! assert_eq!(cost.floor_micro_usd(), MicroUsd::new(750_000));
//! assert_eq!(serde_json::to_string(&cost)?, "0.75");
//!
//! let error = serde_json::from_str::<Usd>("-0.5").unwrap_err();
//! assert!(
//!     error
//!         .to_string()
//!         .contains("expected a finite, non-negative number of US dollars, not -0.5"),
//!     "{error}",
//! );
//! # Ok::<(), serde_json::Error>(())
//! ```
//!
//! # Rules
//!
//! - Serialize each type exactly as the `f64` or `u64` it replaced, so
//!   frozen catalogs, budgets and decision records keep their bytes.
//! - Refuse a negative or non-finite `f64` wherever a [`Usd`] or
//!   [`UsdPerMTok`] is built: in `new`, in `TryFrom` and on deserializing.
//! - State what each operation on money does on overflow. Arithmetic on
//!   [`Usd`] and [`UsdPerMTok`] returns `None` when it overflows.

use core::fmt;

use serde::{Deserialize, Serialize};

use crate::BilledTokens;

/// A number that [`Usd`] or [`UsdPerMTok`] refuses: negative, infinite or
/// NaN.
///
/// Its message names the unit and the number, such as `expected a finite,
/// non-negative number of US dollars per million tokens, not -1`.
/// Deserializing reports the same message.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[error("expected a finite, non-negative number of {unit}, not {value}")]
pub struct MoneyError {
    value: f64,
    /// The unit's plural name, such as `US dollars`.
    unit: &'static str,
}

/// Defines a money type named `$name` over a finite, non-negative `f64`
/// counted in `$unit`. The type-specific documentation and operations are
/// written at the call. The body names every path absolutely, so it expands
/// the same whatever the calling module imports.
macro_rules! checked_f64 {
    (
        $(#[$meta:meta])*
        pub struct $name:ident(f64);
        unit = $unit:literal;
    ) => {
        $(#[$meta])*
        #[derive(
            ::core::clone::Clone,
            ::core::marker::Copy,
            ::core::fmt::Debug,
            ::core::default::Default,
            ::core::cmp::PartialEq,
            ::core::cmp::PartialOrd,
            ::serde::Serialize,
            ::serde::Deserialize,
        )]
        #[serde(try_from = "f64", into = "f64")]
        pub struct $name(f64);

        impl $name {
            /// Zero, which is also the default.
            pub const ZERO: Self = Self(0.0);

            #[doc = ::core::concat!("`value` ", $unit, ", or `None` when `value` is negative,")]
            /// infinite or NaN. `TryFrom<f64>` gives a
            /// [`MoneyError`](crate::MoneyError) instead.
            ///
            /// Negative zero is accepted and kept, so it serializes as it was
            /// read. It is a `const fn`, so a constant is checked when the
            /// program is compiled: `const { Self::new(0.04).expect("valid") }`.
            #[must_use]
            pub const fn new(value: f64) -> ::core::option::Option<Self> {
                if value.is_finite() && value >= 0.0 {
                    ::core::option::Option::Some(Self(value))
                } else {
                    ::core::option::Option::None
                }
            }

            #[doc = ::core::concat!("The number of ", $unit, ", for a boundary that has no typed")]
            /// form, such as a wire field.
            #[must_use]
            pub const fn get(self) -> f64 {
                self.0
            }
        }

        impl ::core::convert::TryFrom<f64> for $name {
            type Error = $crate::MoneyError;

            fn try_from(value: f64) -> ::core::result::Result<Self, $crate::MoneyError> {
                Self::new(value).ok_or($crate::MoneyError { value, unit: $unit })
            }
        }

        impl ::core::convert::From<$name> for f64 {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl ::core::fmt::Display for $name {
            /// Writes the number alone, without a unit. A precision, such as
            /// `{:.6}`, applies to the number.
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                ::core::fmt::Display::fmt(&self.0, f)
            }
        }
    };
}

checked_f64! {
    /// An amount of US dollars: finite and not negative.
    ///
    /// It is a cost that the catalog estimates from token counts, a charge
    /// that a decision backend reports, or a reference estimate. Budgets
    /// count whole [`MicroUsd`] instead, rounded down from an amount by
    /// [`floor_micro_usd`](Self::floor_micro_usd).
    pub struct Usd(f64);
    unit = "US dollars";
}

checked_f64! {
    /// A price in US dollars per million tokens: finite and not negative,
    /// as the model catalog and models.dev state token prices.
    ///
    /// [`cost`](Self::cost) gives the [`Usd`] that a number of tokens costs
    /// at this rate.
    pub struct UsdPerMTok(f64);
    unit = "US dollars per million tokens";
}

impl Usd {
    /// The sum of both amounts, or `None` when it overflows `f64`.
    #[must_use]
    pub const fn checked_add(self, other: Self) -> Option<Self> {
        Self::new(self.0 + other.0)
    }

    /// The amount in whole millionths of a US dollar, rounded down. An
    /// amount of `u64::MAX` millionths or more gives `u64::MAX`.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the amount is finite and not negative, and the cast rounds toward zero and saturates at u64::MAX"
    )]
    pub fn floor_micro_usd(self) -> MicroUsd {
        MicroUsd((self.0 * 1_000_000.0).floor() as u64)
    }
}

impl UsdPerMTok {
    /// What `tokens` billed tokens cost at this rate, or `None` when the
    /// rate times the count overflows `f64`.
    ///
    /// It multiplies before it divides by one million, so a whole-dollar or
    /// binary-fraction rate times a count below 2^53 is exact until the
    /// division, which rounds once.
    ///
    /// ```
    /// use verona_types::{BaselineTokens, BilledTokens, UsdPerMTok};
    ///
    /// let rate = UsdPerMTok::new(3.0).expect("a valid rate");
    /// let (baseline, billed) = (BaselineTokens::new(240_000), BilledTokens::new(250_000));
    /// let cost = rate.cost(billed);
    /// # assert!(cost.is_some());
    /// ```
    ///
    /// A provider never bills Verona's offline count, so a baseline count
    /// has no price:
    ///
    /// ```compile_fail,E0308
    /// use verona_types::{BaselineTokens, BilledTokens, UsdPerMTok};
    ///
    /// let rate = UsdPerMTok::new(3.0).expect("a valid rate");
    /// let (baseline, billed) = (BaselineTokens::new(240_000), BilledTokens::new(250_000));
    /// let cost = rate.cost(baseline);
    /// # assert!(cost.is_some());
    /// ```
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "a count above 2^53 tokens loses only digits far below a price's own precision"
    )]
    pub fn cost(self, tokens: BilledTokens) -> Option<Usd> {
        Usd::new(tokens.get() as f64 * self.0 / 1_000_000.0)
    }
}

/// A whole number of millionths of a US dollar, the unit that budgets count
/// cost in. It serializes as the bare integer, such as `cost_microusd =
/// 500000` for 50 US cents.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct MicroUsd(u64);

impl MicroUsd {
    /// No money.
    pub const ZERO: Self = Self(0);

    /// `micro_usd` millionths of a US dollar. Any number is accepted.
    #[must_use]
    pub const fn new(micro_usd: u64) -> Self {
        Self(micro_usd)
    }

    /// The number of millionths, for a boundary that has no typed form,
    /// such as a budget control that counts every metric as a `u64`.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for MicroUsd {
    /// Writes the number alone, without a unit.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFUSED: [f64; 4] = [-1.0, -f64::MIN_POSITIVE, f64::INFINITY, f64::NAN];

    #[test]
    fn construction_and_deserializing_refuse_negative_and_non_finite_numbers() {
        for value in REFUSED.into_iter().chain([f64::NEG_INFINITY]) {
            assert_eq!(Usd::new(value), None, "{value}");
            assert_eq!(UsdPerMTok::new(value), None, "{value}");
            assert!(Usd::try_from(value).is_err(), "{value}");
            assert!(UsdPerMTok::try_from(value).is_err(), "{value}");
        }
        assert_eq!(
            UsdPerMTok::try_from(-1.0).unwrap_err().to_string(),
            "expected a finite, non-negative number of US dollars per million tokens, not -1"
        );
        assert_eq!(
            Usd::try_from(f64::NAN).unwrap_err().to_string(),
            "expected a finite, non-negative number of US dollars, not NaN"
        );
        let error = serde_json::from_str::<UsdPerMTok>("-3").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("US dollars per million tokens, not -3"),
            "{error}"
        );
        assert!(serde_json::from_str::<Usd>("-0.000001").is_err());
        assert!(serde_json::from_str::<Usd>(r#""1""#).is_err());
        assert!(serde_json::from_str::<MicroUsd>("-1").is_err());
        assert!(serde_json::from_str::<MicroUsd>("1.5").is_err());
    }

    #[test]
    fn zero_and_large_finite_numbers_are_accepted() {
        for value in [0.0, -0.0, 0.04, 1e300, f64::MAX] {
            assert_eq!(Usd::new(value).map(Usd::get), Some(value));
            assert_eq!(UsdPerMTok::try_from(value).map(f64::from), Ok(value));
        }
        assert_eq!(Usd::default(), Usd::ZERO);
        assert_eq!(UsdPerMTok::default(), UsdPerMTok::ZERO);
        assert_eq!(MicroUsd::default(), MicroUsd::ZERO);
    }

    #[test]
    fn serialized_form_is_the_bare_number_an_f64_or_u64_has() {
        for value in [
            0.0,
            -0.0,
            3.0,
            0.3,
            1.25,
            7.56e-6,
            1.644_000_000_000_000_2e-5,
            1e21,
        ] {
            let plain = serde_json::to_string(&value).unwrap();
            for text in [
                serde_json::to_string(&Usd::new(value).unwrap()).unwrap(),
                serde_json::to_string(&UsdPerMTok::new(value).unwrap()).unwrap(),
            ] {
                assert_eq!(text, plain);
            }
            let read: Usd = serde_json::from_str(&plain).unwrap();
            assert_eq!(read.get().to_bits(), value.to_bits(), "{plain}");
        }
        // models.dev writes whole-dollar prices as integers.
        assert_eq!(
            serde_json::from_str::<UsdPerMTok>("15").unwrap(),
            UsdPerMTok::new(15.0).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&MicroUsd::new(500_000)).unwrap(),
            "500000"
        );
        assert_eq!(
            serde_json::from_str::<MicroUsd>("500000").unwrap(),
            MicroUsd::new(500_000)
        );
        assert_eq!(
            serde_json::to_string(&Some(Usd::ZERO)).unwrap(),
            serde_json::to_string(&Some(0.0)).unwrap()
        );
    }

    #[test]
    fn cost_scales_per_million_and_overflow_is_unknown() {
        let rate = UsdPerMTok::new(4.0).unwrap();
        assert_eq!(rate.cost(BilledTokens::new(250_000)), Usd::new(1.0));
        assert_eq!(rate.cost(BilledTokens::ZERO), Some(Usd::ZERO));
        assert_eq!(
            UsdPerMTok::ZERO.cost(BilledTokens::new(u64::MAX)),
            Some(Usd::ZERO)
        );
        // The reference rate SubQ estimates with, multiplied first.
        let reference = UsdPerMTok::new(0.04).unwrap();
        assert_eq!(
            reference.cost(BilledTokens::new(411)).map(Usd::get),
            Some(f64::from(411_u32) * 0.04 / 1_000_000.0)
        );
        let largest = UsdPerMTok::new(f64::MAX).unwrap();
        assert_eq!(
            largest.cost(BilledTokens::new(1)),
            Usd::new(f64::MAX / 1_000_000.0)
        );
        assert_eq!(largest.cost(BilledTokens::new(2)), None);
    }

    #[test]
    fn checked_add_is_unknown_on_overflow() {
        let half = Usd::new(0.5).unwrap();
        assert_eq!(half.checked_add(half), Usd::new(1.0));
        assert_eq!(
            Usd::new(f64::MAX).unwrap().checked_add(half),
            Usd::new(f64::MAX)
        );
        assert_eq!(
            Usd::new(f64::MAX)
                .unwrap()
                .checked_add(Usd::new(f64::MAX).unwrap()),
            None
        );
    }

    #[test]
    fn floor_micro_usd_rounds_down_and_saturates() {
        let micro = |usd: f64| Usd::new(usd).unwrap().floor_micro_usd().get();
        assert_eq!(micro(0.0), 0);
        assert_eq!(micro(-0.0), 0);
        assert_eq!(micro(0.000_000_9), 0);
        assert_eq!(micro(0.000_001), 1);
        assert_eq!(micro(1.999_999_9), 1_999_999);
        assert_eq!(micro(5.0), 5_000_000);
        assert_eq!(micro(1e300), u64::MAX);
        assert_eq!(micro(f64::MAX), u64::MAX);
        assert_eq!(MicroUsd::new(42).to_string(), "42");
    }

    #[test]
    fn display_writes_the_number_with_any_precision() {
        let usd = Usd::new(0.000_016_44).unwrap();
        assert_eq!(format!("{usd:.6}"), "0.000016");
        assert_eq!(UsdPerMTok::new(3.0).unwrap().to_string(), "3");
    }

    #[test]
    fn constants_are_checked_when_compiled() {
        const RATE: UsdPerMTok = UsdPerMTok::new(0.04).expect("a valid rate");
        assert_eq!(RATE.get(), 0.04);
    }

    /// Imports nothing, so `checked_f64!` compiles here only because its body
    /// names every path absolutely.
    mod no_imports {
        checked_f64! {
            /// A money type defined where nothing is imported.
            #[expect(
                unnameable_types,
                reason = "the macro makes every type `pub`, and only these tests name this one"
            )]
            pub struct Bare(f64);
            unit = "bare units";
        }
    }

    #[test]
    fn the_macro_expands_in_a_module_that_imports_nothing() {
        use no_imports::Bare;

        assert_eq!(Bare::new(0.0), Some(Bare::ZERO));
        assert_eq!(Bare::new(1.5).map(Bare::get), Some(1.5));
        assert_eq!(
            Bare::try_from(-1.0).unwrap_err().to_string(),
            "expected a finite, non-negative number of bare units, not -1"
        );
        assert_eq!(
            serde_json::to_string(&Bare::new(2.0).unwrap()).unwrap(),
            "2.0"
        );
        assert_eq!(f64::from(serde_json::from_str::<Bare>("3").unwrap()), 3.0);
        assert_eq!(Bare::new(0.25).unwrap().to_string(), "0.25");
    }
}
