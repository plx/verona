//! What the Messages API accepts from each Claude model (#218, #778).
//!
//! [`ModelCapabilities::for_model`] is the one table of per-model facts that
//! the Anthropic adapter reads: thinking modes, effort levels, assistant
//! prefill, forced tool choice, `system` messages, manual interleaving, the
//! default effort and the effort cap with thinking off. [`Reasoning::for_model`],
//! [`Reasoning::supports_manual_interleaving`] and [`default_effort`] are
//! views of it. Adapters read the table instead of matching model ids.
//!
//! The table also says how long Anthropic keeps data to serve a model (#1258),
//! which [`Catalog::data_retention`](crate::model::Catalog::data_retention)
//! reads for role resolution.
//!
//! The models.dev snapshot exposes a reasoning flag. The provider's
//! documentation supplies the rest:
//! [thinking modes](https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting),
//! [effort levels](https://platform.claude.com/docs/en/build-with-claude/effort),
//! [prefill](https://platform.claude.com/docs/en/build-with-claude/working-with-messages#putting-words-in-claudes-mouth),
//! [`system` messages](https://platform.claude.com/docs/en/build-with-claude/working-with-messages#system-role-in-messages),
//! [forced tool use](https://platform.claude.com/docs/en/agents-and-tools/tool-use/define-tools#forcing-tool-use)
//! and [data retention](https://platform.claude.com/docs/en/manage-claude/api-and-data-retention#model-specific-data-retention-requirements).
//! A model can leave the table once no route Verona supports can call it
//! ([model deprecations](https://platform.claude.com/docs/en/about-claude/model-deprecations)).

use std::time::Duration;

use verona_types::{ModelIdParts, ReasoningEffort};

/// How long Anthropic keeps prompts and output for a model that it designates
/// a Covered Model, as documented on 22 December 2026.
const COVERED_MODEL_RETENTION: Duration = Duration::from_hours(30 * 24);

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
        ModelCapabilities::for_model(deployment).is_some_and(|model| model.manual_interleaving)
    }

    /// Find the documented capabilities for a model or its dated deployment name.
    /// Unknown models have no published settings in this catalog.
    #[must_use]
    pub fn for_model(deployment: &str) -> Option<Self> {
        ModelCapabilities::for_model(deployment).map(|model| model.reasoning)
    }
}

/// The effort `deployment` applies when a request sends none.
///
/// A model in the table gives its own. Most Claude models default to `high`,
/// so a Claude model the table does not name gets `high`, and any other
/// model gets `None`.
#[must_use]
pub fn default_effort(deployment: &str) -> Option<ReasoningEffort> {
    match ModelCapabilities::for_model(deployment) {
        Some(model) => Some(model.default_effort),
        None => base_model_id(deployment)
            .starts_with("claude-")
            .then_some(ReasoningEffort::High),
    }
}

/// What the Messages API accepts from one Claude model.
///
/// Every Claude model in the bundled catalog has an entry, and so does each
/// older model that a route Verona supports can still call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate rule of the Messages API, not a state"
)]
pub struct ModelCapabilities {
    /// Thinking modes and effort levels.
    pub reasoning: Reasoning,
    /// Whether the conversation may end with an assistant message (prefill).
    /// Claude 4.6 and later models reject it.
    pub assistant_prefill: bool,
    /// Whether `tool_choice` may be `any` or `tool`. The newest models reject
    /// both.
    pub forced_tool_choice: bool,
    /// Whether `messages` may hold `system` messages.
    pub system_messages: bool,
    /// Whether the interleaved-thinking beta lets a manual token budget span
    /// several tool calls.
    pub manual_interleaving: bool,
    /// The effort the model applies when a request sends none.
    pub default_effort: ReasoningEffort,
    /// The most effort the model accepts with thinking disabled or between
    /// tools, when that is less than it accepts with thinking on.
    pub effort_cap_without_thinking: Option<ReasoningEffort>,
    /// How long Anthropic keeps prompts and output to serve the model, unless
    /// it has approved the organization to use the model without. Zero for a
    /// model that an organization with zero data retention can use.
    pub data_retention: Duration,
}

impl ModelCapabilities {
    /// The capabilities of `deployment`, matched on its [base id](base_model_id):
    /// a cloud prefix such as `us.anthropic.`, a `@` or `:` version, a `-v1`
    /// suffix and a date suffix are ignored. `None` for a model the table does
    /// not name.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "the table: one arm for each group of models that share every value"
    )]
    pub fn for_model(deployment: &str) -> Option<Self> {
        use EffortLevels::{All, Standard, WithMax};
        use ReasoningEffort::{High, Medium};
        use ThinkingModes::{Adaptive, Both, Manual};
        let model = match base_model_id(deployment) {
            "claude-fable-5-2" | "claude-mythos-5-2" | "claude-fable-5-1" | "claude-mythos-5-1" => {
                Self {
                    reasoning: Reasoning {
                        modes: Adaptive,
                        can_disable: false,
                        between_tools: false,
                        efforts: All,
                    },
                    assistant_prefill: false,
                    forced_tool_choice: false,
                    system_messages: true,
                    manual_interleaving: false,
                    default_effort: High,
                    effort_cap_without_thinking: None,
                    data_retention: COVERED_MODEL_RETENTION,
                }
            }
            "claude-fable-5" | "claude-mythos-5" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: false,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: true,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: COVERED_MODEL_RETENTION,
            },
            "claude-opus-5-6" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: false,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: false,
                system_messages: true,
                manual_interleaving: false,
                default_effort: Medium,
                effort_cap_without_thinking: None,
                data_retention: COVERED_MODEL_RETENTION,
            },
            "claude-sonnet-5-6" | "claude-opus-5-5" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: false,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: false,
                system_messages: true,
                manual_interleaving: false,
                default_effort: Medium,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-sonnet-5-5" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: false,
                    between_tools: true,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: false,
                system_messages: true,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: Some(High),
                data_retention: Duration::ZERO,
            },
            "claude-opus-5" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: true,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: true,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: Some(High),
                data_retention: Duration::ZERO,
            },
            "claude-haiku-5-5" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: true,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: true,
                manual_interleaving: false,
                default_effort: Medium,
                effort_cap_without_thinking: Some(High),
                data_retention: Duration::ZERO,
            },
            "claude-opus-4-8" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: true,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: true,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-sonnet-5" | "claude-opus-4-7" => Self {
                reasoning: Reasoning {
                    modes: Adaptive,
                    can_disable: true,
                    between_tools: false,
                    efforts: All,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: false,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-mythos-preview" => Self {
                reasoning: Reasoning {
                    modes: Both,
                    can_disable: false,
                    between_tools: false,
                    efforts: WithMax,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: false,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-opus-4-6" => Self {
                reasoning: Reasoning {
                    modes: Both,
                    can_disable: true,
                    between_tools: false,
                    efforts: WithMax,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: false,
                manual_interleaving: false,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-sonnet-4-6" => Self {
                reasoning: Reasoning {
                    modes: Both,
                    can_disable: true,
                    between_tools: false,
                    efforts: WithMax,
                },
                assistant_prefill: false,
                forced_tool_choice: true,
                system_messages: false,
                manual_interleaving: true,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-opus-4-5" => Self {
                reasoning: Reasoning {
                    modes: Manual,
                    can_disable: true,
                    between_tools: false,
                    efforts: Standard,
                },
                assistant_prefill: true,
                forced_tool_choice: true,
                system_messages: false,
                manual_interleaving: true,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            "claude-haiku-4-5" => Self {
                reasoning: Reasoning {
                    modes: Manual,
                    can_disable: true,
                    between_tools: false,
                    efforts: EffortLevels::None,
                },
                assistant_prefill: true,
                forced_tool_choice: true,
                system_messages: false,
                manual_interleaving: true,
                default_effort: High,
                effort_cap_without_thinking: None,
                data_retention: Duration::ZERO,
            },
            _ => return None,
        };
        Some(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bedrock, family::ModelFamily};

    /// Every base id the table names.
    const NAMED: [&str; 20] = [
        "claude-fable-5-2",
        "claude-mythos-5-2",
        "claude-fable-5-1",
        "claude-mythos-5-1",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-opus-5",
        "claude-haiku-5-5",
        "claude-opus-4-8",
        "claude-sonnet-5",
        "claude-opus-4-7",
        "claude-mythos-preview",
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-opus-4-5",
        "claude-haiku-4-5",
    ];

    #[test]
    fn every_bundled_claude_model_has_an_entry() {
        let catalog = crate::snapshot::bundled().expect("the bundled snapshot loads");
        let mut claude = 0;
        for model in catalog.models() {
            let base = base_model_id(model.id.as_str());
            if base.starts_with("claude-") {
                claude += 1;
                assert!(
                    ModelCapabilities::for_model(model.id.as_str()).is_some(),
                    "{} ({base}) has no entry",
                    model.id
                );
            }
        }
        assert!(claude > 0, "the snapshot names Claude models");
    }

    #[test]
    fn dated_and_prefixed_ids_resolve_to_the_base_entry() {
        for base in NAMED {
            let entry = ModelCapabilities::for_model(base);
            assert!(entry.is_some(), "{base}");
            for id in [
                format!("{base}-20260101"),
                format!("{base}@20260101"),
                format!("anthropic.{base}-v1"),
                format!("us.anthropic.{base}-20260101-v1:0"),
            ] {
                assert_eq!(ModelCapabilities::for_model(&id), entry, "{id}");
            }
        }
    }

    #[test]
    fn retired_and_unknown_models_have_no_entry() {
        for id in [
            "claude-3-7-sonnet",
            "claude-3-7-sonnet-20250219",
            "claude-sonnet-4-5",
            "claude-sonnet-4-5@20250929",
            "claude-opus-4-1",
            "claude-opus-4-1@20250805",
            "claude-opus-4",
            "claude-opus-4@20250514",
            "claude-sonnet-4",
            "claude-sonnet-4@20250514",
            "claude-future-9",
            "gpt-5.1",
            "",
        ] {
            assert_eq!(ModelCapabilities::for_model(id), None, "{id}");
            assert_eq!(Reasoning::for_model(id), None, "{id}");
            assert!(!Reasoning::supports_manual_interleaving(id), "{id}");
        }
    }

    #[test]
    fn views_read_the_table() {
        for base in NAMED {
            let entry = ModelCapabilities::for_model(base).expect("an entry");
            assert_eq!(Reasoning::for_model(base), Some(entry.reasoning), "{base}");
            assert_eq!(
                Reasoning::supports_manual_interleaving(base),
                entry.manual_interleaving,
                "{base}"
            );
            assert_eq!(default_effort(base), Some(entry.default_effort), "{base}");
        }
    }

    #[test]
    fn default_effort_falls_back_to_high_only_for_claude_models() {
        for id in ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5-5"] {
            assert_eq!(default_effort(id), Some(ReasoningEffort::Medium), "{id}");
        }
        assert_eq!(
            default_effort("us.anthropic.claude-haiku-5-5"),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(
            default_effort("claude-sonnet-5-5"),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            default_effort("claude-future-9"),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            default_effort("anthropic.claude-future-9-v1:0"),
            Some(ReasoningEffort::High)
        );
        assert_eq!(default_effort("gpt-5.1"), None);
    }

    #[test]
    fn efforts_in_the_table_are_ones_the_model_accepts() {
        for base in NAMED {
            let entry = ModelCapabilities::for_model(base).expect("an entry");
            // Standard levels stop at high. A model with no effort parameter
            // works at the level most models default to, high.
            let highest = match entry.reasoning.efforts {
                EffortLevels::None | EffortLevels::Standard => ReasoningEffort::High,
                EffortLevels::WithMax | EffortLevels::All => ReasoningEffort::Max,
            };
            assert!(entry.default_effort <= highest, "{base}");
            if let Some(cap) = entry.effort_cap_without_thinking {
                assert!(
                    entry.reasoning.can_disable || entry.reasoning.between_tools,
                    "{base} caps a mode it does not accept"
                );
                assert!(cap < highest, "{base} caps nothing");
            }
        }
    }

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
