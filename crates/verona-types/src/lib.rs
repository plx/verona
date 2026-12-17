//! Shared vocabulary types and the clock. No I/O except reading the wall
//! clock.
//!
//! Part of the Verona coding-agent harness. This crate sits at the bottom of
//! the workspace: it depends on nothing in the workspace and uses only the
//! dependencies that `crates/verona-core/tests/workspace_layout.rs` allows,
//! so every crate may depend on it. Shared vocabulary that the data-model
//! spec does not name belongs here; the ids the spec names stay in
//! `verona_model::id`. See `AGENTS.md` at the repository root.
//!
//! # Time
//!
//! The [`time`] module holds the one wall-clock instant type,
//! [`Timestamp`](time::Timestamp), and the [`Clock`](time::Clock) that
//! code takes to read the current time. `Timestamp` is the one type here
//! that the data-model spec names (spec 3.2); it lives here so that every
//! crate can reach it, and `verona_model::refs::Timestamp` names it too.
//!
//! This crate does no I/O, with one exception: [`SystemClock`]
//! (`time::SystemClock`) reads the system's wall clock. It is the only
//! sanctioned way to read the wall clock for a timestamp. A host makes one
//! and passes it down, and library code takes a `&dyn Clock` or
//! `Arc<dyn Clock>` from its caller. `verona-model` and `verona-content`
//! never name `SystemClock`; `crates/verona-core/tests/workspace_layout.rs`
//! checks that.
//!
//! [`SystemClock`]: time::SystemClock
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
//! # Types
//!
//! - [`ProviderId`], a provider's registration key, and [`ModelId`], a
//!   model id as the provider's API names it.
//! - [`RoleId`], the name of a role.
//!
//! # Money
//!
//! [`Usd`] is an amount of US dollars and [`UsdPerMTok`] a price in US
//! dollars per million tokens. Each holds an `f64` that is finite and not
//! negative, checked wherever one is built or read, and serializes as the
//! bare number. [`MicroUsd`] is a whole number of millionths of a US dollar,
//! the unit budgets count in. [`UsdPerMTok::cost`] prices a token count and
//! [`Usd::floor_micro_usd`] rounds an amount down to [`MicroUsd`].

mod money;
mod newtype;
mod provider;
mod role;
pub mod time;

pub use money::{MicroUsd, MoneyError, Usd, UsdPerMTok};
pub use provider::{ModelId, ProviderId};
pub use role::RoleId;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{ModelId, ProviderId, RoleId};

    #[test]
    fn the_ids_keep_the_bare_string_form() {
        let provider = ProviderId::new("anthropic");
        let model = ModelId::new("claude-opus-5-5");
        let role = RoleId::new("main");
        assert_eq!(
            serde_json::to_string(&(&provider, &model, &role)).unwrap(),
            r#"["anthropic","claude-opus-5-5","main"]"#
        );
        let back: (ProviderId, ModelId, RoleId) =
            serde_json::from_str(r#"["anthropic","claude-opus-5-5","main"]"#).unwrap();
        assert_eq!(back, (provider, model, role));
    }

    #[test]
    fn a_map_keyed_by_an_id_is_found_by_str() {
        let models = BTreeMap::from([(ModelId::new("claude-opus-5-5"), 1)]);
        assert_eq!(models.get("claude-opus-5-5"), Some(&1));
        let providers = BTreeMap::from([(ProviderId::new("openai"), 2)]);
        assert_eq!(providers.get("openai"), Some(&2));
    }
}
