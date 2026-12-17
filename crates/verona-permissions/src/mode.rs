//! Permission modes. Owned by #66 (Permission rules, modes, and matcher).
//!
//! A mode sets the baseline for calls that no rule settles. Rules sit on
//! top of it: a deny rule blocks in every mode and an ask rule asks in every
//! mode. [`crate::matcher`] documents the full order.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How permissive the session is for calls that no rule settles.
///
/// Modes serialize in kebab case: `default`, `accept-edits`, `plan` and
/// `bypass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Read-only tools run, and anything else asks unless a rule allows it.
    #[default]
    Default,
    /// Like [`Mode::Default`], and file edits inside the workspace run
    /// without asking.
    AcceptEdits,
    /// Read-only planning. A tool that is not read-only is denied, even when
    /// an allow rule covers it.
    Plan,
    /// Everything runs unless a deny or ask rule covers it. Allow rules have
    /// no effect. A managed [`Ceiling`](crate::rule::Ceiling) can turn this
    /// mode off. Only a host that embeds Verona can set one, through
    /// `SchedulerConfig::rules`: the `verona` CLI has no managed settings
    /// source (#138).
    Bypass,
}

impl Mode {
    /// Every mode, from the most cautious baseline to the least.
    pub const ALL: [Mode; 4] = [Mode::Plan, Mode::Default, Mode::AcceptEdits, Mode::Bypass];

    /// The mode's name as it appears in configuration and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Mode::Default => "default",
            Mode::AcceptEdits => "accept-edits",
            Mode::Plan => "plan",
            Mode::Bypass => "bypass",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error returned when a string names no [`Mode`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown permission mode `{0}`; expected default, accept-edits, plan or bypass")]
pub struct ParseModeError(pub String);

impl FromStr for Mode {
    type Err = ParseModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Mode::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or_else(|| ParseModeError(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for mode in Mode::ALL {
            assert_eq!(mode.as_str().parse::<Mode>(), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{}\"", mode.as_str()));
            assert_eq!(serde_json::from_str::<Mode>(&json).unwrap(), mode);
        }
    }

    #[test]
    fn unknown_name_is_an_error() {
        let err = "acceptEdits".parse::<Mode>().unwrap_err();
        assert_eq!(err, ParseModeError("acceptEdits".to_owned()));
        assert!(err.to_string().contains("accept-edits"));
    }

    #[test]
    fn default_mode_is_default() {
        assert_eq!(Mode::default(), Mode::Default);
    }
}
