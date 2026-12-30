//! [`ReasoningEffort`], how much reasoning to ask of a model, shared by role
//! preferences, canonical requests and the provider adapters.
//!
//! Owned by #777: Define each duplicated closed vocabulary once.

use std::fmt;

use serde::{Deserialize, Serialize};

/// How much reasoning effort to ask of a model.
///
/// The levels are the union of what current providers accept. A provider
/// adapter maps each level to the nearest one its API supports and records
/// the mapping. Levels serialize in snake case, which for these one-word
/// names is the same as [`ReasoningEffort::as_str`]: `none`, `minimal`,
/// `low`, `medium`, `high`, `xhigh` and `max`. The order of the variants is
/// the order of the levels, from no reasoning to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// No extended reasoning.
    None,
    /// The least reasoning a model offers while still reasoning.
    Minimal,
    /// Low effort: fast and cheap.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra-high effort for long-horizon work.
    Xhigh,
    /// The most effort a model offers.
    Max,
}

impl ReasoningEffort {
    /// Every level, from no reasoning to the most.
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    /// The level's name as configuration and the wire spell it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::ReasoningEffort;

    #[test]
    fn names_match_the_serde_form_and_round_trip() {
        for effort in ReasoningEffort::ALL {
            let json = serde_json::to_string(&effort).unwrap();
            assert_eq!(json, format!("\"{}\"", effort.as_str()));
            assert_eq!(effort.to_string(), effort.as_str());
            assert_eq!(
                serde_json::from_str::<ReasoningEffort>(&json).unwrap(),
                effort
            );
        }
    }

    #[test]
    fn all_is_in_order() {
        let mut sorted = ReasoningEffort::ALL;
        sorted.sort_unstable();
        assert_eq!(sorted, ReasoningEffort::ALL);
    }
}
