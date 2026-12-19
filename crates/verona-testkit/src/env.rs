//! On-off switches that tests read from the environment. Owned by #915.
//!
//! A test that can rewrite its checked-in files instead of comparing with
//! them, a harness that can record instead of replay, a test that can keep
//! its scratch project, or a test that calls a live service only when told
//! to asks [`flag`] whether its switch is on. Every switch therefore reads
//! its value the same way: unset, empty, `0`, `false`, `no` and `off` mean
//! off, and any other value means on.
//!
//! | Variable | When on |
//! | --- | --- |
//! | `VERONA_KEEP_EXAMPLE` | verona-cli's `inspect_a_finished_command` test keeps its example project and prints its directory and ids. |
//! | `VERONA_RECORD` | [`CassetteSession`](crate::cassette::CassetteSession) records instead of replaying. |
//! | `VERONA_TOKEN_DRIFT_LIVE` | verona-tokens' ignored `scheduled_token_drift` test sends live requests to the Claude count endpoint. |
//! | `VERONA_UPDATE_CONFIG_REFERENCE` | verona-config's `reference` test rewrites the section table in `docs/configuration.md`. |
//! | `VERONA_UPDATE_CONVENTIONS_BASELINE` | verona-core's `conventions` test rewrites `conventions.baseline` to the debt that remains. |
//! | `VERONA_UPDATE_DECISION_PAIRS` | verona-core's `engine_api` test rewrites the frozen decision evaluation pairs. |
//! | `VERONA_UPDATE_PROTOCOL_BINDINGS` | verona-protocol's bindings test rewrites the client bindings in `crates/verona-protocol/bindings`. |
//! | `VERONA_UPDATE_SNAPSHOTS` | verona-prompt's `system_prompt` test rewrites its snapshots. |
//! | `VERONA_UPDATE_STREAM_GOLDENS` | verona-provider-anthropic's stream decoding test rewrites its golden files. |
//!
//! ```no_run
//! if verona_testkit::env::flag("VERONA_UPDATE_SNAPSHOTS") {
//!     // Write the new snapshot instead of comparing with it.
//! }
//! ```

/// Whether the switch in the environment variable `name` is on.
///
/// Unset, empty, `0`, `false`, `no` and `off` mean off, ignoring ASCII case
/// and surrounding whitespace. Any other value means on. A value that is not
/// valid Unicode counts as unset.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "the one place the test harness reads its own switches, which configure tests rather than the product"
)]
pub fn flag(name: &str) -> bool {
    is_on(std::env::var(name).ok().as_deref())
}

/// Whether a switch's value, `None` when the variable is unset, means on
/// under the rule [`flag`] applies.
pub(crate) fn is_on(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        !matches!(value.as_str(), "" | "0" | "false" | "no" | "off")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_empty_and_negative_values_are_off() {
        for value in [
            None,
            Some(""),
            Some("  "),
            Some("0"),
            Some("false"),
            Some("FALSE"),
            Some("no"),
            Some(" No "),
            Some("off"),
            Some("Off"),
        ] {
            assert!(!is_on(value), "{value:?}");
        }
    }

    #[test]
    fn any_other_value_is_on() {
        for value in ["1", "true", "TRUE", "yes", "on", " 1 ", "2", "anything"] {
            assert!(is_on(Some(value)), "{value:?}");
        }
    }

    #[test]
    fn an_unset_variable_is_off() {
        assert!(!flag("VERONA_TESTKIT_SWITCH_THAT_NOTHING_SETS"));
    }
}
