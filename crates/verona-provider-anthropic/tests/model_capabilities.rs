//! What each per-model capability lookup answers, model by model.
//!
//! Part of #778: Model capability tables from the catalog.
//!
//! The adapter reads five per-model facts: the catalog's reasoning settings
//! and manual interleaving, the prefill, forced tool choice and `system`
//! message rules, the effort the provider applies when a request sends none
//! (which cache reports compare), and the effort cap with disabled or
//! between-tools thinking. They come from one catalog table,
//! `verona_catalog::anthropic::ModelCapabilities`. This test records what
//! each answers for every model the table names, plus retired models, a dated
//! id, a cloud-prefixed id, an unknown `claude-` id and a non-Claude id. It
//! reads the last two through what the adapter does with them, so the rows
//! hold however the lookups are arranged. A change to a row is a change in
//! behavior, and the pull request that makes it says why. A new row can change
//! what a request for that model lowers to, for example a `system` message
//! where user text went before, and then `lower::ADAPTER_VERSION` changes too.

#![cfg(test)]

use serde_json::{Value, json};
use verona_catalog::anthropic::{ModelCapabilities, Reasoning};
use verona_content::item::{Item, Role};
use verona_provider::event::Usage;
use verona_provider::request::{CanonicalRequest, RequestItem, ToolChoice, ToolDefinition};
use verona_provider_anthropic::cache::CacheHistory;
use verona_provider_anthropic::lower::{ModelRules, Rejection, Violation, lower};
use verona_types::time::Timestamp;

/// Every model the table names, then the edge cases.
const MODELS: [&str; 29] = [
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
    "claude-sonnet-5",
    "claude-haiku-5-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-mythos-preview",
    "claude-opus-4-6",
    "claude-sonnet-4-6",
    "claude-opus-4-5",
    "claude-sonnet-4-5",
    "claude-haiku-4-5",
    "claude-opus-4-1",
    "claude-opus-4",
    "claude-sonnet-4",
    "claude-3-7-sonnet",
    "claude-haiku-4-5-20251001",
    "us.anthropic.claude-opus-4-6-v1:0",
    "claude-future-9",
    "gpt-5.1",
];

/// One row per model, in the order of [`MODELS`]. The columns:
///
/// 1. `Reasoning::for_model`: thinking modes, effort levels, and `disable`
///    and `between` when those modes are accepted; `-` for no entry.
/// 2. `Reasoning::supports_manual_interleaving`.
/// 3. `ModelRules::for_model`: `P` for assistant prefill, `F` for a forced
///    tool choice, `S` for `system` messages, `-` for each rule refused.
/// 4. The effort a cache comparison assumes when a request sends none.
/// 5. The thinking mode and effort pairs refused for exceeding the effort
///    cap with disabled or between-tools thinking.
const EXPECTED: &str = "\
claude-fable-5-2 | Adaptive All | - | --S | high | -
claude-mythos-5-2 | Adaptive All | - | --S | high | -
claude-fable-5-1 | Adaptive All | - | --S | high | -
claude-mythos-5-1 | Adaptive All | - | --S | high | -
claude-fable-5 | Adaptive All | - | -FS | high | -
claude-mythos-5 | Adaptive All | - | -FS | high | -
claude-opus-5-6 | Adaptive All | - | --S | medium | -
claude-sonnet-5-6 | Adaptive All | - | --S | medium | -
claude-opus-5-5 | Adaptive All | - | --S | medium | -
claude-sonnet-5-5 | Adaptive All between | - | --S | high | between_tools+xhigh between_tools+max
claude-opus-5 | Adaptive All disable | - | -FS | high | disabled+xhigh disabled+max
claude-sonnet-5 | Adaptive All disable | - | -F- | high | -
claude-haiku-5-5 | Adaptive All disable | - | -FS | medium | disabled+xhigh disabled+max
claude-opus-4-8 | Adaptive All disable | - | -FS | high | -
claude-opus-4-7 | Adaptive All disable | - | -F- | high | -
claude-mythos-preview | Both WithMax | - | -F- | high | -
claude-opus-4-6 | Both WithMax disable | - | -F- | high | -
claude-sonnet-4-6 | Both WithMax disable | interleave | -F- | high | -
claude-opus-4-5 | Manual Standard disable | interleave | PF- | high | -
claude-sonnet-4-5 | Manual None disable | interleave | PF- | high | -
claude-haiku-4-5 | Manual None disable | interleave | PF- | high | -
claude-opus-4-1 | - | - | --- | high | -
claude-opus-4 | - | - | --- | high | -
claude-sonnet-4 | - | - | --- | high | -
claude-3-7-sonnet | - | - | --- | high | -
claude-haiku-4-5-20251001 | Manual None disable | interleave | PF- | high | -
us.anthropic.claude-opus-4-6-v1:0 | Both WithMax disable | - | -F- | high | -
claude-future-9 | - | - | --- | high | -
gpt-5.1 | - | - | --- | - | -
";

#[test]
fn each_lookup_answers_as_recorded_for_every_model() {
    let expected: Vec<&str> = EXPECTED.lines().collect();
    assert_eq!(expected.len(), MODELS.len(), "one expected row per model");
    let mut differences = Vec::new();
    for (model, expected) in MODELS.into_iter().zip(expected) {
        let actual = row(model);
        if actual != expected {
            differences.push(format!("expected {expected}\n     got {actual}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn row(model: &str) -> String {
    let reasoning = Reasoning::for_model(model).map_or_else(
        || "-".to_owned(),
        |reasoning| {
            let mut text = format!("{:?} {:?}", reasoning.modes, reasoning.efforts);
            if reasoning.can_disable {
                text.push_str(" disable");
            }
            if reasoning.between_tools {
                text.push_str(" between");
            }
            text
        },
    );
    let interleave = if Reasoning::supports_manual_interleaving(model) {
        "interleave"
    } else {
        "-"
    };
    let rules = ModelRules::for_model(model);
    let rules: String = [
        (rules.assistant_prefill, 'P'),
        (rules.forced_tool_choice, 'F'),
        (rules.system_messages, 'S'),
    ]
    .into_iter()
    .map(|(accepted, letter)| if accepted { letter } else { '-' })
    .collect();
    let default_effort = default_effort(model).unwrap_or("-");
    let capped = capped(model);
    let capped = if capped.is_empty() {
        "-".to_owned()
    } else {
        capped.join(" ")
    };
    format!("{model} | {reasoning} | {interleave} | {rules} | {default_effort} | {capped}")
}

/// The output effort a cache comparison treats as equal to sending none:
/// the one whose explicit form does not count as a changed setting.
fn default_effort(model: &str) -> Option<&'static str> {
    let unset = json!({
        "model": model,
        "messages": [{"role": "user", "content": [{"type": "text", "text": "Hi."}]}],
    });
    let mut found = None;
    for effort in ["low", "medium", "high", "xhigh", "max"] {
        let mut history = CacheHistory::default();
        history.observe("p", &unset, &Usage::default(), Timestamp::from_millis(0));
        let mut explicit = unset.clone();
        explicit["output_config"] = json!({"effort": effort});
        let report = history.observe("p", &explicit, &Usage::default(), Timestamp::from_millis(1));
        if report.first_difference.as_deref() != Some("/output_config/effort") {
            assert_eq!(found, None, "{model} has two default efforts");
            found = Some(effort);
        }
    }
    found
}

/// The problem `lower` reports for an effort above the cap with disabled or
/// between-tools thinking.
const CAP_PROBLEM: &str = "selected thinking mode requires high effort or lower";

/// The thinking mode and effort pairs `lower` refuses because the effort is
/// above what the mode allows.
fn capped(model: &str) -> Vec<String> {
    let mut capped = Vec::new();
    for mode in ["disabled", "between_tools"] {
        for effort in ["high", "xhigh", "max"] {
            let extras = json!({
                "thinking": {"type": mode},
                "output_config": {"effort": effort},
            });
            if refusals(model, &extras).contains(&CAP_PROBLEM) {
                capped.push(format!("{mode}+{effort}"));
            }
        }
    }
    capped
}

/// The reasoning problems `lower` reports for a request with `extras`.
fn refusals(model: &str, extras: &Value) -> Vec<&'static str> {
    let mut request = request(model);
    request.extras.insert(
        verona_types::ANTHROPIC_NAMESPACE.clone(),
        extras.as_object().cloned().expect("an object"),
    );
    violations(&request)
        .into_iter()
        .filter_map(|violation| {
            if let Violation::UnsupportedReasoning { problem, .. } = violation {
                Some(problem)
            } else {
                None
            }
        })
        .collect()
}

/// The problem `lower` reports for an explicit effort or thinking setting on
/// a model without an entry.
const NO_ENTRY_PROBLEM: &str = "no catalog entry for explicit reasoning controls";

#[test]
fn explicit_reasoning_is_refused_as_unknown_exactly_where_the_table_has_no_entry() {
    for model in MODELS {
        let no_entry = ModelCapabilities::for_model(model).is_none();
        for extras in [
            json!({"output_config": {"effort": "high"}}),
            json!({"thinking": {"type": "enabled", "budget_tokens": 1024}}),
        ] {
            let refused = refusals(model, &extras).contains(&NO_ENTRY_PROBLEM);
            assert_eq!(refused, no_entry, "{model}: {extras}");
        }
    }
}

#[test]
fn a_forced_tool_choice_is_refused_exactly_where_the_table_says() {
    for model in MODELS {
        let mut request = request(model);
        request.preamble.tools.push(ToolDefinition::function(
            "tool-read",
            "read",
            "Read a file.",
            json!({"type": "object"}),
        ));
        request.tool_choice = ToolChoice::Tool {
            name: "read".into(),
        };
        let refused = violations(&request)
            .iter()
            .any(|violation| matches!(violation, Violation::ForcedToolChoice { .. }));
        let accepted =
            ModelCapabilities::for_model(model).is_some_and(|model| model.forced_tool_choice);
        assert_eq!(refused, !accepted, "{model}");
    }
}

#[test]
fn a_prefill_is_refused_exactly_where_the_table_says() {
    for model in MODELS {
        let mut request = request(model);
        request.items.push(RequestItem::new(
            "e2",
            Item::text(Role::Assistant, "The answer is ("),
        ));
        let refused = violations(&request)
            .iter()
            .any(|violation| matches!(violation, Violation::AssistantPrefill { .. }));
        let accepted =
            ModelCapabilities::for_model(model).is_some_and(|model| model.assistant_prefill);
        assert_eq!(refused, !accepted, "{model}");
    }
}

/// A one-turn request to `model`.
fn request(model: &str) -> CanonicalRequest {
    let mut request = CanonicalRequest::new(model);
    request
        .items
        .push(RequestItem::new("e1", Item::text(Role::User, "Hi.")));
    request
}

/// The Messages API rules `request` breaks; none if it lowers.
fn violations(request: &CanonicalRequest) -> Vec<Violation> {
    match lower(request) {
        Ok(_) => Vec::new(),
        Err(Rejection::Violations(violations)) => violations,
        Err(other) => panic!("{}: {other:?}", request.model),
    }
}
