//! Documented Messages reasoning capabilities by model generation (#218).
//!
//! The models.dev snapshot exposes a reasoning flag. The provider's
//! [thinking modes](https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting)
//! and [effort levels](https://platform.claude.com/docs/en/build-with-claude/effort)
//! supply the finer distinctions.

/// `claude-...` with any platform prefix, version and date suffix removed.
#[must_use]
pub fn base_model_id(model: &str) -> &str {
    let id = model.find("claude-").map_or(model, |start| &model[start..]);
    let id = id.split(['@', ':']).next().unwrap_or(id);
    let id = strip_numbered_suffix(id, "-v", 1);
    strip_numbered_suffix(id, "-", 8)
}

/// `id` without a trailing `marker` and at least `digits` ASCII digits.
fn strip_numbered_suffix<'a>(id: &'a str, marker: &str, digits: usize) -> &'a str {
    match id.rfind(marker) {
        Some(at) => {
            let tail = &id[at + marker.len()..];
            if tail.len() >= digits && tail.bytes().all(|byte| byte.is_ascii_digit()) {
                &id[..at]
            } else {
                id
            }
        }
        None => id,
    }
}

/// Supported forms of thinking when it is enabled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThinkingModes {
    /// Requires an explicit token budget.
    Manual,
    /// Uses adaptive thinking exclusively.
    Adaptive,
    /// Accepts adaptive thinking and a manual budget.
    Both,
}

/// Which optional effort levels this model accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffortLevels {
    /// The model has no output effort parameter.
    None,
    /// Low, medium and high.
    Standard,
    /// Low, medium, high and max.
    WithMax,
    /// All five levels, including xhigh.
    All,
}

/// Thinking settings known to be supported by a Messages model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reasoning {
    /// Modes available when thinking is on.
    pub modes: ThinkingModes,
    /// Whether an explicit disabled mode is accepted.
    pub can_disable: bool,
    /// Whether the alternative between-tools mode is available.
    pub between_tools: bool,
    /// Available output effort levels.
    pub efforts: EffortLevels,
}

impl Reasoning {
    /// Whether the interleaved-thinking beta permits a manual token budget
    /// to span multiple tool calls on this deployment.
    #[must_use]
    pub fn supports_manual_interleaving(deployment: &str) -> bool {
        matches!(
            base_model_id(deployment),
            "claude-sonnet-4-6"
                | "claude-opus-4-5"
                | "claude-sonnet-4-5"
                | "claude-haiku-4-5"
                | "claude-opus-4-1"
                | "claude-sonnet-4"
                | "claude-opus-4"
        )
    }

    /// Find the documented capabilities for a model or its dated deployment name.
    /// Unknown models have no published settings in this catalog.
    #[must_use]
    pub fn for_model(deployment: &str) -> Option<Self> {
        use EffortLevels::{All, Standard, WithMax};
        use ThinkingModes::{Adaptive, Both, Manual};
        let id = base_model_id(deployment);
        let (modes, can_disable, efforts) = match id {
            "claude-fable-5-2" | "claude-mythos-5-2" | "claude-fable-5-1" | "claude-mythos-5-1"
            | "claude-fable-5" | "claude-mythos-5" | "claude-opus-5-5" | "claude-sonnet-5-5" => {
                (Adaptive, false, All)
            }
            "claude-opus-5" | "claude-sonnet-5" | "claude-haiku-5-5" | "claude-opus-4-8"
            | "claude-opus-4-7" => (Adaptive, true, All),
            "claude-mythos-preview" => (Both, false, WithMax),
            "claude-opus-4-6" | "claude-sonnet-4-6" => (Both, true, WithMax),
            "claude-opus-4-5" => (Manual, true, Standard),
            "claude-sonnet-4-5" | "claude-haiku-4-5" | "claude-opus-4-1" | "claude-opus-4"
            | "claude-sonnet-4" | "claude-3-7-sonnet" => (Manual, true, EffortLevels::None),
            _ => return None,
        };
        Some(Self {
            modes,
            can_disable,
            between_tools: id == "claude-sonnet-5-5",
            efforts,
        })
    }
}
