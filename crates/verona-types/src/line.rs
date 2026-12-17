//! [`LineNumber`], a line number that counts from 1, and [`LineRange`], an
//! inclusive range of them, with their errors [`ZeroLineNumber`] and
//! [`ReversedLineRange`].
//!
//! Owned by #776: Line numbers and line ranges as validated types.
//!
//! A line number names one line of a text, and the first line is line 1, so
//! no line number is 0. Holding a [`LineNumber`] proves that, and holding a
//! [`LineRange`] also proves that the range ends no earlier than it starts.
//! Both check their values in every constructor and when they deserialize.
//!
//! A count is not a line number. How many lines to read, and how many
//! results to skip before the first one shown (the grep tool's `offset`), are
//! counts that may be 0, and they stay plain integers.
//!
//! ```
//! use verona_types::{LineNumber, LineRange};
//!
//! let range = LineRange::new(LineNumber::new(2)?, LineNumber::new(7)?)?;
//! assert_eq!(range.line_count().get(), 6);
//! assert_eq!(serde_json::to_string(&range)?, r#"{"start":2,"end":7}"#);
//!
//! assert!(LineNumber::new(0).is_err());
//! assert!(serde_json::from_str::<LineRange>(r#"{"start":7,"end":2}"#).is_err());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Rules
//!
//! - Keep the serialized forms: a [`LineNumber`] is a plain integer and a
//!   [`LineRange`] an object with `start` and `end`, the form that frozen
//!   `Attachment` objects hold.
//! - Reject 0 and a range that ends before it starts in every constructor
//!   and in `Deserialize`. Never loosen the types.
//! - A field whose stored or model-facing form writes 0 for "no line" holds
//!   an `Option<LineNumber>` and reads and writes the 0 through a serde
//!   helper at the field, as `SpillPage`
//!   (`crates/verona-context/src/spill.rs`) does.

use std::fmt;
use std::num::NonZeroU64;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A line number, counting from 1: the first line of a text is line 1.
///
/// It holds a [`NonZeroU64`], so no value is 0. [`LineNumber::new`],
/// `TryFrom<u64>` and deserializing all reject 0 with [`ZeroLineNumber`].
/// It serializes as a plain integer and displays as one.
///
/// ```
/// use verona_types::LineNumber;
///
/// let line = LineNumber::new(7)?;
/// assert_eq!(line.get(), 7);
/// assert_eq!(line.to_string(), "7");
/// assert_eq!(serde_json::to_string(&line)?, "7");
/// assert_eq!(serde_json::from_str::<LineNumber>("7")?, line);
/// assert!(serde_json::from_str::<LineNumber>("0").is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct LineNumber(NonZeroU64);

impl LineNumber {
    /// Line 1, the first line of a text.
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    /// The line numbered `number`, counting from 1.
    ///
    /// # Errors
    ///
    /// Returns [`ZeroLineNumber`] if `number` is 0.
    pub const fn new(number: u64) -> Result<Self, ZeroLineNumber> {
        match NonZeroU64::new(number) {
            Some(number) => Ok(Self(number)),
            None => Err(ZeroLineNumber),
        }
    }

    /// The number, which is at least 1.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// The line `lines` lines after this one, or the last line a `u64`
    /// can number if that is further.
    ///
    /// ```
    /// use verona_types::LineNumber;
    ///
    /// assert_eq!(LineNumber::FIRST.saturating_add(4).get(), 5);
    /// assert_eq!(LineNumber::FIRST.saturating_add(u64::MAX).get(), u64::MAX);
    /// ```
    #[must_use]
    pub const fn saturating_add(self, lines: u64) -> Self {
        Self(self.0.saturating_add(lines))
    }
}

impl TryFrom<u64> for LineNumber {
    type Error = ZeroLineNumber;

    fn try_from(number: u64) -> Result<Self, Self::Error> {
        Self::new(number)
    }
}

impl From<LineNumber> for u64 {
    fn from(line: LineNumber) -> Self {
        line.get()
    }
}

impl fmt::Display for LineNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// The error for a line number of 0. Line numbers count from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("line numbers count from 1, so 0 is not a line number")]
pub struct ZeroLineNumber;

/// An inclusive range of lines, such as lines 2 to 7 of a file. Its end is
/// never before its start, so it holds at least one line.
///
/// It serializes as an object with two plain integers, `start` and `end`,
/// such as `{"start":2,"end":7}`. [`LineRange::new`] checks the order, and
/// deserializing checks both line numbers and the order. A struct can embed
/// the two fields in its own object with `#[serde(flatten)]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineRange {
    start: LineNumber,
    end: LineNumber,
}

impl LineRange {
    /// The lines from `start` to `end`, both included.
    ///
    /// # Errors
    ///
    /// Returns [`ReversedLineRange`] if `end` is before `start`.
    pub const fn new(start: LineNumber, end: LineNumber) -> Result<Self, ReversedLineRange> {
        if end.get() < start.get() {
            return Err(ReversedLineRange { start, end });
        }
        Ok(Self { start, end })
    }

    /// The first line in the range.
    #[must_use]
    pub const fn start(self) -> LineNumber {
        self.start
    }

    /// The last line in the range.
    #[must_use]
    pub const fn end(self) -> LineNumber {
        self.end
    }

    /// How many lines the range holds, at least 1.
    #[must_use]
    pub const fn line_count(self) -> NonZeroU64 {
        // `end - start` is at most `u64::MAX - 1`, so adding 1 never
        // saturates.
        NonZeroU64::MIN.saturating_add(self.end.get() - self.start.get())
    }
}

/// The serialized form of a [`LineRange`], before its order is checked.
#[derive(Serialize, Deserialize)]
#[serde(rename = "LineRange")]
struct Fields {
    start: LineNumber,
    end: LineNumber,
}

impl Serialize for LineRange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Fields {
            start: self.start,
            end: self.end,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LineRange {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Fields { start, end } = Fields::deserialize(deserializer)?;
        Self::new(start, end).map_err(serde::de::Error::custom)
    }
}

/// The error for a line range that ends before it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("a line range cannot end at line {end}, before its start at line {start}")]
pub struct ReversedLineRange {
    /// The first line asked for.
    pub start: LineNumber,
    /// The last line asked for, which is before `start`.
    pub end: LineNumber,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(number: u64) -> LineNumber {
        LineNumber::new(number).expect("a test line number is at least 1")
    }

    #[test]
    fn every_constructor_of_a_line_number_rejects_zero() {
        assert_eq!(LineNumber::new(0), Err(ZeroLineNumber));
        assert_eq!(LineNumber::try_from(0), Err(ZeroLineNumber));
        let error = serde_json::from_value::<LineNumber>(serde_json::json!(0))
            .expect_err("0 is not a line number");
        assert_eq!(error.to_string(), ZeroLineNumber.to_string());
        assert!(serde_json::from_str::<LineNumber>("0").is_err());
        assert_eq!(
            ZeroLineNumber.to_string(),
            "line numbers count from 1, so 0 is not a line number"
        );
    }

    #[test]
    fn every_constructor_of_a_line_number_accepts_one_and_up() {
        assert_eq!(LineNumber::new(1), Ok(LineNumber::FIRST));
        assert_eq!(LineNumber::try_from(1), Ok(LineNumber::FIRST));
        assert_eq!(
            serde_json::from_str::<LineNumber>("1").expect("1 is a line number"),
            LineNumber::FIRST
        );
        assert_eq!(line(u64::MAX).get(), u64::MAX);
        assert_eq!(LineNumber::FIRST.get(), 1);
    }

    #[test]
    fn a_line_number_round_trips_through_json_as_a_plain_integer() {
        let seven = line(7);
        assert_eq!(serde_json::to_string(&seven).expect("serialize"), "7");
        assert_eq!(serde_json::to_value(seven).expect("serialize"), 7);
        assert_eq!(
            serde_json::from_str::<LineNumber>("7").expect("deserialize"),
            seven
        );
        assert_eq!(u64::from(seven), 7);
        assert_eq!(seven.to_string(), "7");
    }

    #[test]
    fn a_line_number_rejects_what_is_not_a_positive_integer() {
        for json in ["-1", "1.5", "\"7\"", "null"] {
            assert!(serde_json::from_str::<LineNumber>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn line_numbers_order_by_number() {
        assert!(line(2) < line(10));
        assert_eq!(line(3).saturating_add(4), line(7));
        assert_eq!(line(u64::MAX).saturating_add(1), line(u64::MAX));
    }

    #[test]
    fn a_line_range_rejects_an_end_before_its_start() {
        assert_eq!(
            LineRange::new(line(5), line(2)),
            Err(ReversedLineRange {
                start: line(5),
                end: line(2)
            })
        );
        assert_eq!(
            ReversedLineRange {
                start: line(5),
                end: line(2)
            }
            .to_string(),
            "a line range cannot end at line 2, before its start at line 5"
        );
        let error = serde_json::from_value::<LineRange>(serde_json::json!({"start": 5, "end": 2}))
            .expect_err("the range is reversed");
        assert_eq!(
            error.to_string(),
            "a line range cannot end at line 2, before its start at line 5"
        );
    }

    #[test]
    fn a_line_range_rejects_line_zero_when_it_deserializes() {
        for json in [r#"{"start":0,"end":2}"#, r#"{"start":0,"end":0}"#] {
            let error = serde_json::from_str::<LineRange>(json).expect_err("line 0");
            assert!(
                error.to_string().starts_with(&ZeroLineNumber.to_string()),
                "{json}: {error}"
            );
        }
        assert!(serde_json::from_str::<LineRange>(r#"{"start":2}"#).is_err());
    }

    #[test]
    fn a_line_range_has_its_ends_and_a_line_count() {
        let one = LineRange::new(line(4), line(4)).expect("one line");
        assert_eq!((one.start(), one.end()), (line(4), line(4)));
        assert_eq!(one.line_count().get(), 1);
        let six = LineRange::new(line(2), line(7)).expect("six lines");
        assert_eq!((six.start(), six.end()), (line(2), line(7)));
        assert_eq!(six.line_count().get(), 6);
        let all = LineRange::new(LineNumber::FIRST, line(u64::MAX)).expect("every line");
        assert_eq!(all.line_count().get(), u64::MAX);
    }

    #[test]
    fn a_line_range_round_trips_through_json_as_start_and_end() {
        let range = LineRange::new(line(2), line(7)).expect("a range");
        let json = serde_json::to_string(&range).expect("serialize");
        assert_eq!(json, r#"{"start":2,"end":7}"#);
        assert_eq!(
            serde_json::from_str::<LineRange>(&json).expect("deserialize"),
            range
        );
    }

    #[test]
    fn a_flattened_line_range_keeps_its_fields_in_the_outer_object() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Outer {
            Selection {
                path: String,
                #[serde(flatten)]
                lines: LineRange,
            },
        }

        let json = r#"{"kind":"selection","path":"a.rs","start":2,"end":7}"#;
        let outer: Outer = serde_json::from_str(json).expect("deserialize");
        assert_eq!(
            outer,
            Outer::Selection {
                path: "a.rs".into(),
                lines: LineRange::new(line(2), line(7)).expect("a range"),
            }
        );
        assert_eq!(serde_json::to_string(&outer).expect("serialize"), json);
        for bad in [
            r#"{"kind":"selection","path":"a.rs","start":0,"end":7}"#,
            r#"{"kind":"selection","path":"a.rs","start":5,"end":2}"#,
        ] {
            assert!(serde_json::from_str::<Outer>(bad).is_err(), "{bad}");
        }
    }
}
