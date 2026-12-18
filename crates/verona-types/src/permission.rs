//! [`PermissionMode`], the baseline for tool calls that no permission rule
//! settles, shared by the permission matcher, the client protocol and the
//! CLI; and [`ParsePermissionModeError`], the error for a name that is not a
//! mode.
//!
//! Owned by #777: Define each duplicated closed vocabulary once. The
//! definition moved here from `verona_permissions::mode::Mode`, and
//! `limited_by` from `verona_protocol::command::PermissionMode`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How permissive the session is for calls that no rule settles.
///
/// A mode sets the baseline, and rules sit on top of it: a deny rule blocks
/// in every mode and an ask rule asks in every mode. Modes serialize in kebab
/// case, as configuration and the wire spell them: `default`,
/// `accept-edits`, `plan` and `bypass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Read-only tools run, and anything else asks unless a rule allows it.
    #[default]
    Default,
    /// Like [`PermissionMode::Default`], and file edits inside the workspace
    /// run without asking.
    AcceptEdits,
    /// Read-only planning. A tool that is not read-only is denied, even when
    /// an allow rule covers it.
    Plan,
    /// Everything runs unless a deny or ask rule covers it. Allow rules have
    /// no effect. A managed ceiling (`verona_permissions::rule::Ceiling`) can
    /// turn this mode off. Only a host that embeds Verona can set one, through
    /// `SchedulerConfig::rules`: the `verona` CLI has no managed settings
    /// source (#138).
    Bypass,
}

impl PermissionMode {
    /// Every mode, from the most cautious baseline to the least.
    pub const ALL: [PermissionMode; 4] = [
        PermissionMode::Plan,
        PermissionMode::Default,
        PermissionMode::AcceptEdits,
        PermissionMode::Bypass,
    ];

    /// The mode's name as it appears in configuration and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            PermissionMode::Default => "default",
            PermissionMode::AcceptEdits => "accept-edits",
            PermissionMode::Plan => "plan",
            PermissionMode::Bypass => "bypass",
        }
    }

    /// The more restrictive of a requested mode and a host or parent
    /// ceiling: whichever comes first in [`PermissionMode::ALL`].
    #[must_use]
    pub const fn limited_by(self, ceiling: Self) -> Self {
        match (self, ceiling) {
            (Self::Plan, _) | (_, Self::Plan) => Self::Plan,
            (Self::Default, _) | (_, Self::Default) => Self::Default,
            (Self::AcceptEdits, _) | (_, Self::AcceptEdits) => Self::AcceptEdits,
            (Self::Bypass, Self::Bypass) => Self::Bypass,
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error returned when a string names no [`PermissionMode`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown permission mode `{0}`; expected default, accept-edits, plan or bypass")]
pub struct ParsePermissionModeError(String);

impl ParsePermissionModeError {
    /// The name as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for PermissionMode {
    type Err = ParsePermissionModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        PermissionMode::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or_else(|| ParsePermissionModeError(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for mode in PermissionMode::ALL {
            assert_eq!(mode.as_str().parse::<PermissionMode>(), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{}\"", mode.as_str()));
            assert_eq!(serde_json::from_str::<PermissionMode>(&json).unwrap(), mode);
        }
    }

    #[test]
    fn unknown_name_is_an_error() {
        let err = "acceptEdits".parse::<PermissionMode>().unwrap_err();
        assert_eq!(err.as_str(), "acceptEdits");
        assert!(err.to_string().contains("accept-edits"));
    }

    #[test]
    fn default_mode_is_default() {
        assert_eq!(PermissionMode::default(), PermissionMode::Default);
    }

    #[test]
    fn limited_by_keeps_the_mode_that_comes_first_in_all() {
        for (i, requested) in PermissionMode::ALL.into_iter().enumerate() {
            for (j, ceiling) in PermissionMode::ALL.into_iter().enumerate() {
                let expected = PermissionMode::ALL[i.min(j)];
                assert_eq!(
                    requested.limited_by(ceiling),
                    expected,
                    "{requested} {ceiling}"
                );
            }
        }
    }
}
