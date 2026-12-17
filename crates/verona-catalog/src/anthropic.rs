//! Documented Messages reasoning capabilities by model generation (#218).
//!
//! The models.dev snapshot exposes a reasoning flag. The provider's
//! [thinking modes](https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting)
//! and [effort levels](https://platform.claude.com/docs/en/build-with-claude/effort)
//! supply the finer distinctions.

use verona_types::ModelIdParts;

/// The base id of a model id, such as `claude-opus-4-5` for
/// `us.anthropic.claude-opus-4-5-20251101-v1:0`: the id without its routing
/// prefix, platform prefix, or a Claude id's date, alias or platform revision
/// ([`ModelIdParts::base`]).
#[must_use]
pub fn base_model_id(model: &str) -> &str {
    ModelIdParts::parse(model).base()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bedrock, family::ModelFamily};

    /// Each provider's form of a model id, with its base id, its model
    /// family, and the Bedrock deployment `bedrock::claude` picks, if any.
    const FORMS: &[(&str, &str, &str, Option<&str>)] = &[
        // Anthropic Messages API.
        (
            "claude-sonnet-4-6",
            "claude-sonnet-4-6",
            "claude",
            Some("anthropic.claude-sonnet-4-6"),
        ),
        (
            "claude-haiku-4-5-20251001",
            "claude-haiku-4-5",
            "claude",
            Some("anthropic.claude-haiku-4-5-20251001-v1:0"),
        ),
        (
            "claude-3-5-haiku-latest",
            "claude-3-5-haiku",
            "claude",
            None,
        ),
        // Amazon Bedrock foundation ids and cross-region inference profiles.
        (
            "anthropic.claude-opus-4-6-v1",
            "claude-opus-4-6",
            "claude",
            Some("anthropic.claude-opus-4-6-v1"),
        ),
        (
            "us.anthropic.claude-sonnet-4-6",
            "claude-sonnet-4-6",
            "claude",
            Some("us.anthropic.claude-sonnet-4-6"),
        ),
        (
            "global.anthropic.claude-haiku-4-5-20251001-v1:0",
            "claude-haiku-4-5",
            "claude",
            Some("global.anthropic.claude-haiku-4-5-20251001-v1:0"),
        ),
        // Google Vertex AI.
        (
            "claude-opus-4-5@20251101",
            "claude-opus-4-5",
            "claude",
            None,
        ),
        ("gemini-2.5-pro", "gemini-2.5-pro", "gemini", None),
        // OpenRouter.
        (
            "anthropic/claude-sonnet-4.6",
            "claude-sonnet-4.6",
            "claude",
            None,
        ),
        ("openai/o3-mini", "o3-mini", "gpt", None),
        // OpenAI.
        ("gpt-5", "gpt-5", "gpt", None),
        ("gpt-4o-2024-08-06", "gpt-4o-2024-08-06", "gpt", None),
        ("chatgpt-4o-latest", "chatgpt-4o-latest", "gpt", None),
    ];

    #[test]
    fn every_provider_form_of_an_id_reads_with_one_grammar() {
        for &(id, base, family, deployment) in FORMS {
            assert_eq!(base_model_id(id), base, "{id}");
            let found = ModelFamily::for_model_id(id).expect("a family");
            assert_eq!(found.as_str(), family, "{id}");
            let claude = bedrock::claude(id);
            assert_eq!(claude.map(|c| c.deployment), deployment, "{id}");
            if let Some(claude) = claude {
                assert_eq!(claude.messages, base, "{id}");
            }
        }
    }
}
