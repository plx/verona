//! Validate the final Messages reasoning settings against the model catalog (#218).

use super::{MIN_THINKING_BUDGET, Violation};
use crate::wire::{Effort, MessagesRequest, ThinkingParam, ToolChoiceParam};
use serde_json::Value;
use verona_catalog::anthropic::{EffortLevels, ModelCapabilities, Reasoning, ThinkingModes};
use verona_types::{ModelId, ReasoningEffort};

pub(super) fn validate(
    body: &MessagesRequest,
    headers: &[(String, String)],
    violations: &mut Vec<Violation>,
) {
    let settings = settings(body, headers);
    let (thinking, effort) = match settings {
        Ok(values) => values,
        Err(problem) => {
            violations.push(Violation::UnsupportedReasoning {
                model: ModelId::new(&body.model),
                problem,
            });
            return;
        }
    };
    if thinking.is_none() && effort.is_none() {
        return;
    }
    if let Some(ThinkingParam::Enabled { budget_tokens, .. }) = thinking {
        let interleaved = !body.tools.is_empty()
            && body.max_tokens > 0
            && Reasoning::supports_manual_interleaving(&body.model)
            && has_beta(headers, "interleaved-thinking-2025-05-14");
        if budget_tokens < MIN_THINKING_BUDGET || (!interleaved && budget_tokens >= body.max_tokens)
        {
            violations.push(Violation::InvalidThinkingBudget {
                budget_tokens,
                max_tokens: body.max_tokens,
            });
        }
        if matches!(
            body.tool_choice,
            Some(ToolChoiceParam::Any { .. } | ToolChoiceParam::Tool { .. })
        ) || body
            .extra
            .get("tool_choice")
            .and_then(|v| v["type"].as_str())
            .is_some_and(|kind| matches!(kind, "any" | "tool"))
        {
            violations.push(Violation::ForcedToolChoiceWithThinkingBudget);
        }
    }
    if let Err(problem) = supported(&body.model, thinking, effort) {
        violations.push(Violation::UnsupportedReasoning {
            model: ModelId::new(&body.model),
            problem,
        });
    }
}

fn has_beta(headers: &[(String, String)], beta: &str) -> bool {
    headers
        .iter()
        .any(|(name, value)| name == "anthropic-beta" && value.split(',').any(|v| v.trim() == beta))
}

/// Canonical controls and provider-specific extras take the same validation path.
/// The original extras are still serialized verbatim.
fn settings(
    body: &MessagesRequest,
    headers: &[(String, String)],
) -> Result<(Option<ThinkingParam>, Option<Effort>), &'static str> {
    let mut thinking = body.thinking;
    if let Some(raw) = body.extra.get("thinking") {
        let object = raw.as_object().ok_or("thinking must be an object")?;
        let kind = raw["type"].as_str().ok_or("thinking needs a type")?;
        if (matches!(kind, "disabled" | "between_tools") && object.len() != 1)
            || (kind != "enabled" && object.contains_key("budget_tokens"))
        {
            return Err("thinking mode does not accept these fields");
        }
        let mut shape = raw.clone();
        if raw["display"] == "updates" {
            if !has_beta(headers, "thinking-display-updates-2026-08-18") {
                return Err("updates display requires the thinking-display-updates beta");
            }
            // Validate the mode as an enabled display. Keep the beta value on the wire.
            shape["display"] = Value::String("omitted".into());
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "serde's error can quote the parameter, and the message names the fields to check"
        )]
        let parsed = serde_json::from_value(shape)
            .map_err(|_| "invalid thinking type, display, or budget")?;
        thinking = Some(parsed);
    }
    let config = body.output_config.as_ref();
    let effort = match config.and_then(|v| v.extra.get("effort")) {
        #[expect(
            clippy::map_err_ignore,
            reason = "serde's error can quote the parameter, and the message names the field to check"
        )]
        Some(raw) => {
            Some(serde_json::from_value(raw.clone()).map_err(|_| "invalid output effort")?)
        }
        None => config.and_then(|v| v.effort),
    };
    Ok((thinking, effort))
}

fn supported(
    model: &str,
    thinking: Option<ThinkingParam>,
    effort: Option<Effort>,
) -> Result<(), &'static str> {
    let rules =
        Reasoning::for_model(model).ok_or("no catalog entry for explicit reasoning controls")?;
    match thinking {
        Some(ThinkingParam::Adaptive { .. }) if rules.modes == ThinkingModes::Manual => {
            return Err("adaptive thinking is unavailable; specify a manual budget");
        }
        Some(ThinkingParam::Enabled { .. }) if rules.modes == ThinkingModes::Adaptive => {
            return Err("manual thinking budgets are unavailable");
        }
        Some(ThinkingParam::Disabled) if !rules.can_disable => {
            return Err("thinking cannot be disabled");
        }
        Some(ThinkingParam::BetweenTools) if !rules.between_tools => {
            return Err("between-tools thinking is unavailable");
        }
        Some(ThinkingParam::Disabled | ThinkingParam::BetweenTools) => {
            if let Some(cap) = ModelCapabilities::for_model(model)
                .and_then(|model| model.effort_cap_without_thinking)
                && effort.is_some_and(|effort| ReasoningEffort::from(effort) > cap)
            {
                return Err(above_cap(cap));
            }
        }
        _ => (),
    }
    match (effort, rules.efforts) {
        (Some(_), EffortLevels::None) => Err("this model does not accept output effort"),
        (Some(Effort::Xhigh), EffortLevels::Standard | EffortLevels::WithMax) => {
            Err("xhigh effort is unavailable")
        }
        (Some(Effort::Max), EffortLevels::Standard) => Err("max effort is unavailable"),
        _ => Ok(()),
    }
}

/// Why an effort above `cap` is refused with thinking disabled or between
/// tools.
const fn above_cap(cap: ReasoningEffort) -> &'static str {
    match cap {
        ReasoningEffort::None | ReasoningEffort::Minimal => {
            "selected thinking mode does not accept output effort"
        }
        ReasoningEffort::Low => "selected thinking mode requires low effort",
        ReasoningEffort::Medium => "selected thinking mode requires medium effort or lower",
        ReasoningEffort::High => "selected thinking mode requires high effort or lower",
        ReasoningEffort::Xhigh => "selected thinking mode requires xhigh effort or lower",
        // Nothing is above max.
        ReasoningEffort::Max => "selected thinking mode requires max effort or lower",
    }
}
