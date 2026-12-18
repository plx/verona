//! [`Millis`] and [`Secs`], durations that configuration and tool arguments
//! write as a whole number of a unit, and [`DurationError`], the error for a
//! number that one of them refuses.
//!
//! Owned by the issue "Byte sizes and durations as types, not bare
//! integers" (#774).
//!
//! A setting such as `timeout_ms = 4000` keeps its key and its integer form.
//! Its type carries the range that the setting accepts, as two const generic
//! bounds, so the range is checked once, where the value is read:
//! deserializing, `FromStr` (which clap uses) and `TryFrom<u64>` all refuse
//! a number outside it, with a [`DurationError`] that names the range and
//! the unit. Code that holds a value never checks it again, and turns it
//! into a [`Duration`] with `duration()`, which is exact.
//!
//! Both bounds are inclusive. `MIN` defaults to 0 and `MAX` to `u64::MAX`,
//! so `Millis<1>` is any positive number of milliseconds and `Secs` is any
//! number of seconds.
//!
//! ```
//! use std::time::Duration;
//!
//! use serde::Deserialize;
//! use verona_types::Millis;
//!
//! #[derive(Debug, Deserialize)]
//! struct Settings {
//!     timeout_ms: Millis<1, 60_000>,
//! }
//!
//! let settings: Settings = serde_json::from_str(r#"{"timeout_ms":4000}"#)?;
//! assert_eq!(settings.timeout_ms.get(), 4000);
//! assert_eq!(settings.timeout_ms.duration(), Duration::from_secs(4));
//!
//! let error = serde_json::from_str::<Settings>(r#"{"timeout_ms":0}"#).unwrap_err();
//! assert!(
//!     error
//!         .to_string()
//!         .contains("expected a whole number of milliseconds from 1 to 60000"),
//!     "{error}",
//! );
//! # Ok::<(), serde_json::Error>(())
//! ```
//!
//! # Rules
//!
//! - Read and write a bare whole number of the unit. Serialize exactly the
//!   number that was read, so no stored or configured value changes.
//! - Check the bounds in every way to build one: `new`, `TryFrom<u64>`,
//!   `FromStr` and `Deserialize`. Nothing else builds one.
//! - A setting that moves to one of these types keeps its key, its integer
//!   form and the range it accepted, so no value changes meaning.
//! - Move a value to wider bounds only through `widen`, which does not
//!   compile for narrower ones.

use core::{fmt, str::FromStr};
use std::time::Duration;

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, Unexpected, Visitor},
};

/// The range a duration type accepts, and the name of its unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Bounds {
    min: u64,
    max: u64,
    /// The unit's plural name, such as `milliseconds`.
    unit: &'static str,
}

impl Bounds {
    const fn contains(self, count: u64) -> bool {
        self.min <= count && count <= self.max
    }
}

impl fmt::Display for Bounds {
    /// Writes `a whole number of milliseconds from 1 to 60000`, leaving out a
    /// bound the type does not set: `a whole number of seconds, at least 1`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a whole number of {}", self.unit)?;
        match (self.min, self.max) {
            (0, u64::MAX) => Ok(()),
            (min, u64::MAX) => write!(f, ", at least {min}"),
            (min, max) => write!(f, " from {min} to {max}"),
        }
    }
}

/// A number that [`Millis`] or [`Secs`] refuses: text that is not a whole
/// number, or a number outside the type's bounds.
///
/// Its message names the bounds and the unit, such as
/// `expected a whole number of milliseconds from 1 to 60000`.
/// Deserializing reports the same bounds in serde's own message, which also
/// quotes the value: ``invalid value: integer `0`, expected a whole number
/// of milliseconds from 1 to 60000``.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("expected {bounds}")]
pub struct DurationError {
    bounds: Bounds,
}

/// Reads a whole number within its bounds. A negative number, a fractional
/// number, a string or any other type is refused.
struct CountVisitor(Bounds);

impl Visitor<'_> for CountVisitor {
    type Value = u64;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }

    fn visit_u64<E: de::Error>(self, count: u64) -> Result<u64, E> {
        if self.0.contains(count) {
            Ok(count)
        } else {
            Err(E::invalid_value(Unexpected::Unsigned(count), &self))
        }
    }

    // TOML reads every integer as an `i64`.
    fn visit_i64<E: de::Error>(self, count: i64) -> Result<u64, E> {
        match u64::try_from(count) {
            Ok(count) => self.visit_u64(count),
            Err(_) => Err(E::invalid_value(Unexpected::Signed(count), &self)),
        }
    }
}

/// Defines a bounded duration type named `$name` whose text form counts
/// `$unit` and whose [`Duration`] comes from `$to_duration`.
macro_rules! bounded_duration {
    (
        $(#[$meta:meta])*
        $name:ident, $unit:literal, $to_duration:path
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name<const MIN: u64 = 0, const MAX: u64 = { u64::MAX }>(u64);

        impl<const MIN: u64, const MAX: u64> $name<MIN, MAX> {
            /// The bounds and the unit. Using a type whose `MIN` exceeds its
            /// `MAX` is a compile error.
            const BOUNDS: Bounds = {
                assert!(MIN <= MAX, "a duration type's MIN must not exceed its MAX");
                Bounds {
                    min: MIN,
                    max: MAX,
                    unit: $unit,
                }
            };

            #[doc = concat!("`count` ", $unit, ", or `None` when `count` is outside")]
            /// `MIN..=MAX`. `TryFrom<u64>` gives a [`DurationError`] instead.
            ///
            /// It is a `const fn`, so a default can be checked when the
            /// program is compiled: `const { Self::new(15_000).expect("in
            /// range") }`.
            #[must_use]
            pub const fn new(count: u64) -> Option<Self> {
                if Self::BOUNDS.contains(count) {
                    Some(Self(count))
                } else {
                    None
                }
            }

            #[doc = concat!("The number of ", $unit, ", as configuration writes it.")]
            #[must_use]
            pub const fn get(self) -> u64 {
                self.0
            }

            #[doc = concat!("The [`Duration`] of [`get`](Self::get) ", $unit, ". It is exact.")]
            #[must_use]
            pub const fn duration(self) -> Duration {
                $to_duration(self.0)
            }

            /// The same duration in a type whose bounds contain this type's
            /// bounds. A target that could not hold every value of this type
            /// is a compile error.
            #[must_use]
            pub const fn widen<const LO: u64, const HI: u64>(self) -> $name<LO, HI> {
                const {
                    assert!(
                        LO <= MIN && MAX <= HI,
                        "widen needs a type whose bounds contain this type's bounds"
                    );
                }
                $name(self.0)
            }

            fn error() -> DurationError {
                DurationError {
                    bounds: Self::BOUNDS,
                }
            }
        }

        impl<const MIN: u64, const MAX: u64> TryFrom<u64> for $name<MIN, MAX> {
            type Error = DurationError;

            fn try_from(count: u64) -> Result<Self, DurationError> {
                Self::new(count).ok_or_else(Self::error)
            }
        }

        impl<const MIN: u64, const MAX: u64> FromStr for $name<MIN, MAX> {
            type Err = DurationError;

            /// Parses a whole number of the unit, such as `4000`, as `u64`
            /// does, and checks the bounds. A negative number, a fraction or
            /// a unit suffix is refused.
            fn from_str(text: &str) -> Result<Self, DurationError> {
                text.parse::<u64>()
                    .ok()
                    .and_then(Self::new)
                    .ok_or_else(Self::error)
            }
        }

        impl<const MIN: u64, const MAX: u64> From<$name<MIN, MAX>> for Duration {
            fn from(value: $name<MIN, MAX>) -> Self {
                value.duration()
            }
        }

        impl<const MIN: u64, const MAX: u64> Serialize for $name<MIN, MAX> {
            /// Writes the bare number, such as `4000`.
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_u64(self.0)
            }
        }

        impl<'de, const MIN: u64, const MAX: u64> Deserialize<'de> for $name<MIN, MAX> {
            /// Reads a bare whole number and checks the bounds.
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer
                    .deserialize_u64(CountVisitor(Self::BOUNDS))
                    .map(Self)
            }
        }
    };
}

bounded_duration! {
    /// A duration written as a whole number of milliseconds, from `MIN` to
    /// `MAX` inclusive, such as a `timeout_ms` setting.
    ///
    /// It keeps the count, so it serializes as exactly the number it was
    /// read from, and [`duration`](Self::duration) gives the [`Duration`]
    /// of that many milliseconds without loss. Deserializing, `FromStr`,
    /// `TryFrom<u64>` and [`new`](Self::new) all check the bounds. Several
    /// settings that share a range can share a type alias.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use verona_types::Millis;
    ///
    /// type Timeout = Millis<1, 60_000>;
    ///
    /// let timeout: Timeout = "4000".parse()?;
    /// assert_eq!(timeout.get(), 4000);
    /// assert_eq!(Duration::from(timeout), Duration::from_secs(4));
    /// assert_eq!(serde_json::to_string(&timeout)?, "4000");
    /// assert_eq!(Timeout::new(0), None);
    /// assert_eq!(
    ///     "60001".parse::<Timeout>().unwrap_err().to_string(),
    ///     "expected a whole number of milliseconds from 1 to 60000",
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// [`widen`](Self::widen) moves a value into a type with wider bounds:
    ///
    /// ```
    /// use verona_types::Millis;
    ///
    /// let timeout: Millis<1, 60_000> = Millis::new(4000).expect("in range");
    /// let wider: Millis<1> = timeout.widen();
    /// ```
    ///
    /// Narrower bounds do not compile:
    ///
    /// ```compile_fail,E0080
    /// use verona_types::Millis;
    ///
    /// let timeout: Millis<1, 60_000> = Millis::new(4000).expect("in range");
    /// let narrower: Millis<1, 30_000> = timeout.widen();
    /// ```
    Millis, "milliseconds", Duration::from_millis
}

bounded_duration! {
    /// A duration written as a whole number of seconds, from `MIN` to `MAX`
    /// inclusive, such as a `timeout_secs` setting.
    ///
    /// It works as [`Millis`] does, in seconds.
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// use verona_types::Secs;
    ///
    /// let timeout: Secs<1> = serde_json::from_str("5")?;
    /// assert_eq!(timeout.duration(), Duration::from_secs(5));
    /// assert_eq!(serde_json::to_string(&timeout)?, "5");
    /// assert_eq!(
    ///     serde_json::from_value::<Secs<1>>(0.into()).unwrap_err().to_string(),
    ///     "invalid value: integer `0`, expected a whole number of seconds, at least 1",
    /// );
    /// # Ok::<(), serde_json::Error>(())
    /// ```
    Secs, "seconds", Duration::from_secs
}

#[cfg(test)]
mod tests {
    use super::*;

    type Timeout = Millis<1, 60_000>;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Settings {
        timeout_ms: Timeout,
        quiet_ms: Millis,
        timeout_secs: Secs<1>,
    }

    fn settings(timeout_ms: u64) -> Settings {
        Settings {
            timeout_ms: Timeout::new(timeout_ms).unwrap(),
            quiet_ms: Millis::new(0).unwrap(),
            timeout_secs: Secs::new(30).unwrap(),
        }
    }

    #[test]
    fn both_bounds_are_accepted() {
        for count in [1, 60_000] {
            let timeout = Timeout::new(count).unwrap();
            assert_eq!(timeout.get(), count);
            assert_eq!(Timeout::try_from(count), Ok(timeout));
            assert_eq!(count.to_string().parse::<Timeout>(), Ok(timeout));
            assert_eq!(
                serde_json::from_str::<Timeout>(&count.to_string()).unwrap(),
                timeout
            );
        }
        assert_eq!(Millis::<0>::new(0).unwrap().get(), 0);
        assert_eq!(Secs::<1>::new(u64::MAX).unwrap().get(), u64::MAX);
        assert_eq!(Millis::<5, 5>::new(5).unwrap().get(), 5);
    }

    #[test]
    fn one_past_either_bound_is_refused() {
        let bounds = "a whole number of milliseconds from 1 to 60000";
        for count in [0, 60_001] {
            assert_eq!(Timeout::new(count), None);
            let error = Timeout::try_from(count).unwrap_err();
            assert_eq!(error.to_string(), format!("expected {bounds}"));
            assert_eq!(count.to_string().parse::<Timeout>(), Err(error));
            let error = serde_json::from_value::<Timeout>(count.into()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("invalid value: integer `{count}`, expected {bounds}")
            );
        }
        assert_eq!(Secs::<1>::new(0), None);
        assert_eq!(
            Secs::<1>::try_from(0).unwrap_err().to_string(),
            "expected a whole number of seconds, at least 1"
        );
        assert_eq!(Millis::<5, 5>::new(4), None);
        assert_eq!(Millis::<5, 5>::new(6), None);
    }

    #[test]
    fn only_a_whole_number_is_accepted() {
        let expected = "a whole number of milliseconds from 1 to 60000";
        for (json, refused) in [
            ("1.5", "floating point `1.5`"),
            ("4000.0", "floating point `4000.0`"),
            ("-1", "integer `-1`"),
            (r#""4000""#, r#"string "4000""#),
            ("null", "null"),
        ] {
            let value: serde_json::Value = serde_json::from_str(json).unwrap();
            let message = serde_json::from_value::<Timeout>(value)
                .unwrap_err()
                .to_string();
            assert!(message.contains(refused), "{json}: {message}");
            assert!(message.ends_with(expected), "{json}: {message}");
        }
        for text in ["1.5", "-1", "4000ms", " 4000", "", "18446744073709551616"] {
            assert_eq!(
                text.parse::<Timeout>().unwrap_err().to_string(),
                format!("expected {expected}"),
                "{text:?}"
            );
        }
        let error =
            toml::from_str::<Settings>("timeout_ms = 1.5\nquiet_ms = 0\ntimeout_secs = 1\n")
                .unwrap_err();
        assert!(error.message().contains(expected), "{error}");
        let error = toml::from_str::<Settings>("timeout_ms = 1\nquiet_ms = -1\ntimeout_secs = 1\n")
            .unwrap_err();
        assert_eq!(
            error.message(),
            "invalid value: integer `-1`, expected a whole number of milliseconds"
        );
    }

    #[test]
    fn json_and_toml_give_back_the_same_number() {
        let json = r#"{"timeout_ms":4000,"quiet_ms":0,"timeout_secs":18446744073709551615}"#;
        let decoded: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(decoded.timeout_ms.get(), 4000);
        assert_eq!(serde_json::to_string(&decoded).unwrap(), json);

        // A TOML integer is an `i64`, so the largest it holds is `i64::MAX`.
        let toml_text = "timeout_ms = 60000\nquiet_ms = 100\ntimeout_secs = 9223372036854775807\n";
        let decoded: Settings = toml::from_str(toml_text).unwrap();
        assert_eq!(decoded.timeout_ms, Timeout::new(60_000).unwrap());
        assert_eq!(toml::to_string(&decoded).unwrap(), toml_text);
        let value = toml::Value::try_from(settings(1)).unwrap();
        assert_eq!(value["timeout_ms"].as_integer(), Some(1));
        assert_eq!(value.try_into::<Settings>().unwrap(), settings(1));
    }

    #[test]
    fn the_duration_is_exact() {
        assert_eq!(
            Timeout::new(1).unwrap().duration(),
            Duration::from_millis(1)
        );
        assert_eq!(
            Duration::from(Millis::<0>::new(u64::MAX).unwrap()),
            Duration::from_millis(u64::MAX)
        );
        assert_eq!(
            Secs::<0>::new(u64::MAX).unwrap().duration(),
            Duration::from_secs(u64::MAX)
        );
        assert_eq!(
            Secs::<1, 60>::new(60).unwrap().duration(),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn widening_keeps_the_count() {
        const DEFAULT: Timeout = Timeout::new(15_000).expect("in range");
        let wider: Millis<1, 4_294_967_295> = DEFAULT.widen();
        assert_eq!(wider.get(), 15_000);
        let widest: Millis = DEFAULT.widen();
        assert_eq!(widest.duration(), DEFAULT.duration());
    }

    #[test]
    fn the_message_leaves_out_a_bound_the_type_does_not_set() {
        assert_eq!(
            "x".parse::<Millis>().unwrap_err().to_string(),
            "expected a whole number of milliseconds"
        );
        assert_eq!(
            "x".parse::<Millis<1>>().unwrap_err().to_string(),
            "expected a whole number of milliseconds, at least 1"
        );
        assert_eq!(
            "x".parse::<Secs<0, 10>>().unwrap_err().to_string(),
            "expected a whole number of seconds from 0 to 10"
        );
    }
}
