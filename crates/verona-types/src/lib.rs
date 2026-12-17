//! Shared vocabulary types. No I/O.
//!
//! Part of the Verona coding-agent harness. This crate sits at the bottom of
//! the workspace: it depends on nothing in the workspace, does no I/O and
//! uses only the dependencies that `crates/verona-core/tests/workspace_layout.rs`
//! allows, so every crate may depend on it. Shared vocabulary that the
//! data-model spec does not name belongs here; the ids the spec names stay
//! in `verona_model::id`. See `AGENTS.md` at the repository root.
//!
//! # Value types
//!
//! A value type wraps a primitive so that the compiler tells one concept
//! from another, and, where the concept has a rule, so that holding a value
//! proves the rule was checked. A string-backed value type is one of two
//! kinds.
//!
//! ## Tagging names
//!
//! A **tagging name** is a newtype over `String` with no rule on its value,
//! such as a provider name or the id a provider gave a tool call. It keeps
//! two meanings of one primitive apart and nothing more. It has:
//!
//! - an infallible `new`, `From<String>` and `From<&str>`;
//! - `#[serde(transparent)]`, so it serializes exactly as a bare string.
//!
//! [`string_id!`] defines one.
//!
//! ## Validated strings
//!
//! A **validated string** checks its value when it is built, so code that
//! holds one never checks it again. It has:
//!
//! - `new(..) -> Result<Self, E>`, `TryFrom<String>`, `TryFrom<&str>`, and
//!   `FromStr` so that clap can parse it, all of which run the check;
//! - `#[serde(try_from = "String", into = "String")]`, so deserializing runs
//!   the check too and serializing writes a bare string;
//! - no `From<String>`, because nothing may build one without the check.
//!
//! [`validated_string!`] defines one from a validation function. A type
//! whose construction does more than accept or reject the text, such as
//! one that normalizes it, writes the same shape by hand.
//!
//! ## Both kinds
//!
//! - The field is private.
//! - They provide `as_str`, `Display`, `AsRef<str>` and `Borrow<str>`.
//!   `Borrow<str>` lets a map keyed by the type be queried with a `&str`.
//!   It is sound because the derived `Eq`, `Ord` and `Hash` compare and hash
//!   the inner string exactly as `str` does.
//! - Neither implements `Deref`. A `Deref<Target = str>` would let any value
//!   pass wherever a `&str` is accepted, which erases the distinction the
//!   type exists to keep. Call `as_str` where text is needed.
//!
//! ## Secrets
//!
//! A type that holds a secret never derives `Debug`, and implements neither
//! `Debug` nor `Display` in a way that shows the value. Neither macro here is
//! for secrets: both derive `Debug`, and both display the value. The
//! workspace's secret type arrives with #755.
//!
//! # Money
//!
//! [`Usd`] is an amount of US dollars and [`UsdPerMTok`] a price in US
//! dollars per million tokens. Each holds an `f64` that is finite and not
//! negative, checked wherever one is built or read, and serializes as the
//! bare number. [`MicroUsd`] is a whole number of millionths of a US dollar,
//! the unit budgets count in. [`UsdPerMTok::cost`] prices a token count and
//! [`Usd::floor_micro_usd`] rounds an amount down to [`MicroUsd`].
//!
//! # Byte sizes
//!
//! [`ByteSize`] is a count of bytes. `Display` writes it exactly, such as
//! `32 KiB` or `1500 bytes`, and [`ByteSize::approximate`] writes a
//! measured size to one decimal, such as `1.5 KiB`.
//!
//! # Durations
//!
//! [`Millis`] and [`Secs`] are durations that configuration and tool
//! arguments write as a whole number of milliseconds or seconds. Each
//! carries its accepted range as const generic bounds, such as
//! `Millis<1, 60_000>`, and checks it wherever a value is read.

mod byte_size;
mod duration;
mod money;
mod newtype;

pub use byte_size::{ApproximateByteSize, ByteSize};
pub use duration::{DurationError, Millis, Secs};
pub use money::{MicroUsd, MoneyError, Usd, UsdPerMTok};
