//! Contract and lifecycle applicability regressions (#261).

use super::*;
use proptest::prelude::*;

#[test]
fn the_log_shows_a_name_on_one_line_and_a_point_as_settings_spell_it() {
    use verona_log::{Context, render};

    let name = HandlerName::new("review: input\nend").unwrap();
    assert_eq!(render(&Context::strict(), &name), "review: input\\nend");
    for point in [
        Point::SessionStart,
        Point::SessionEnd,
        Point::BeforeTool,
        Point::AfterTool,
        Point::UserMessage,
        Point::Stop,
        Point::ScopeEnter,
        Point::ScopeClose,
    ] {
        let logged = render(&Context::strict(), &point);
        assert_eq!(serde_json::to_value(point).unwrap(), logged);
    }
}

struct Observer;

#[async_trait]
impl Handler for Observer {
    async fn run(&self, _: &Request) -> Result<Outcome, HandlerError> {
        Ok(Outcome::Continue {})
    }
}

#[test]
fn subscriptions_are_named_and_ordered_per_point() {
    let mut registry = Registry::default();
    for (point, name) in [
        (Point::BeforeTool, "first"),
        (Point::AfterTool, "first"),
        (Point::BeforeTool, "second"),
    ] {
        registry.register(point, name, Arc::new(Observer)).unwrap();
    }
    let blank = RegisterError::Name(HandlerNameError);
    for (name, error) in [
        ("first", RegisterError::Duplicate),
        ("", blank),
        ("  ", blank),
        ("\t\u{2003}", blank),
    ] {
        assert_eq!(
            registry.register(Point::BeforeTool, name, Arc::new(Observer)),
            Err(error)
        );
    }
    assert_eq!(
        registry
            .matching(Point::BeforeTool)
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

#[test]
fn recorded_request_preserves_the_exact_handler_name() {
    let json = r#"{"handler":"  終了:a:b ","session_id":"ses_019b0a1c2d3e7f408000000000000001","source":null,"event":{"point":"session_end"}}"#;
    let request: Request = serde_json::from_str(json).unwrap();
    assert_eq!(request.handler.as_str(), "  終了:a:b ");
    assert_eq!(serde_json::to_string(&request).unwrap(), json);
    for blank in ["", "  ", "\u{2003}"] {
        assert!(serde_json::from_str::<Request>(&json.replace("  終了:a:b ", blank)).is_err());
    }
}

#[test]
fn an_input_edit_cannot_carry_a_tool_name_or_approval() {
    for value in [
        serde_json::json!({"outcome":"modify_input","input":{},"name":"other"}),
        serde_json::json!({"outcome":"modify_input","input":42}),
        serde_json::json!({"outcome":"continue","allow":true}),
        serde_json::json!({"outcome":"approve"}),
    ] {
        assert!(
            serde_json::from_value::<Outcome>(value.clone()).is_err(),
            "{value}"
        );
    }
}

#[test]
fn older_stop_requests_remain_observations() {
    let event: Event = serde_json::from_str(r#"{"point":"stop","reason":"end_turn"}"#).unwrap();
    assert!(!event.can_continue());
    assert_eq!(Registry::default().remaining_continuations(0, 50), 1);
}

#[test]
fn every_decision_at_every_point_preserves_error_precedence() {
    let ok = Ok(());
    let stop = Err(OutcomeError::NoStop);
    let proposal = Err(OutcomeError::NoProposal);
    let ending = Err(OutcomeError::SessionEnding);
    let decisions = [
        Outcome::Continue {},
        Outcome::RequireContinuation {
            reason: "retry".into(),
        },
        Outcome::Block {
            reason: "blocked".into(),
        },
        Outcome::ModifyInput { input: Map::new() },
        Outcome::ModifyInputAndAddContext {
            input: Map::new(),
            text: "note".into(),
        },
        Outcome::AddContext {
            text: "note".into(),
        },
    ];
    let observed = [ok, stop, proposal, proposal, proposal, ok];
    for (point, expected) in [
        (Point::SessionStart, observed),
        (
            Point::SessionEnd,
            [ok, stop, proposal, proposal, proposal, ending],
        ),
        (Point::BeforeTool, [ok, stop, ok, ok, ok, ok]),
        (Point::AfterTool, observed),
        (Point::UserMessage, observed),
        (Point::Stop, [ok, ok, proposal, proposal, proposal, ok]),
        (Point::ScopeEnter, observed),
        (Point::ScopeClose, observed),
    ] {
        assert_eq!(
            decisions
                .each_ref()
                .map(|decision| decision.validate(point)),
            expected,
            "{point:?}"
        );
        let blank = || " \t\n".to_owned();
        assert_eq!(
            Outcome::Block { reason: blank() }.validate(point),
            Err(OutcomeError::BlankBlock)
        );
        assert_eq!(
            Outcome::AddContext { text: blank() }.validate(point),
            Err(OutcomeError::BlankContext)
        );
        assert_eq!(
            Outcome::RequireContinuation { reason: blank() }.validate(point),
            if point == Point::Stop {
                Err(OutcomeError::BlankContinuation)
            } else {
                stop
            }
        );
        assert_eq!(
            Outcome::ModifyInputAndAddContext {
                input: Map::new(),
                text: blank()
            }
            .validate(point),
            if point == Point::BeforeTool {
                Err(OutcomeError::BlankContext)
            } else {
                proposal
            }
        );
    }
}

#[test]
fn only_messages_are_redacted_and_only_effective_continuations_add_input() {
    let mut decisions = [
        Outcome::Continue {},
        Outcome::RequireContinuation {
            reason: "retry".into(),
        },
        Outcome::Block {
            reason: "blocked".into(),
        },
        Outcome::ModifyInput { input: Map::new() },
        Outcome::ModifyInputAndAddContext {
            input: Map::from_iter([("key".to_owned(), Value::String("note".into()))]),
            text: "note".into(),
        },
        Outcome::AddContext {
            text: "note".into(),
        },
    ];
    for (decision, message) in decisions.iter_mut().zip([
        None,
        Some("retry"),
        Some("blocked"),
        None,
        Some("note"),
        Some("note"),
    ]) {
        let field = decision.message_mut();
        assert_eq!(field.as_deref().map(String::as_str), message);
        if let Some(text) = field {
            *text = "masked".into();
        }
    }
    let stop = |remaining| Event::Stop {
        reason: Stop::EndTurn,
        continuations: 0,
        remaining,
    };
    assert_eq!(decisions[1].context(&stop(0)), None);
    assert_eq!(decisions[1].context(&stop(1)), Some("masked"));
    assert_eq!(decisions[5].context(&stop(0)), Some("masked"));
    let Outcome::ModifyInputAndAddContext { input, .. } = &decisions[4] else {
        panic!("combined response")
    };
    assert_eq!(input["key"], "note");
}

proptest! {
    #[test]
    fn continuations_never_exceed_either_allowance(max in any::<u32>(), used in any::<u32>(), left in any::<usize>()) {
        let hooks = Registry::default().with_max_continuations(max);
        let remaining = hooks.remaining_continuations(used, left);
        prop_assert!(remaining as usize <= left);
        prop_assert!(remaining <= max.saturating_sub(used));
        prop_assert_eq!(remaining > 0, used < max && left > 0);
        let event = Event::Stop { reason: Stop::EndTurn, continuations: used, remaining };
        prop_assert_eq!(event.can_continue(), remaining > 0);
        for reason in [Stop::Provider, Stop::IterationLimit, Stop::BudgetLimit, Stop::Interrupted] {
            let terminal = Event::Stop { reason, continuations: used, remaining };
            prop_assert!(!terminal.can_continue());
        }
    }

    #[test]
    fn only_proposals_accept_edits_and_blocks(index in 0_usize..8, text in ".{0,128}") {
        let point = [
            Point::BeforeTool, Point::AfterTool, Point::SessionStart, Point::SessionEnd,
            Point::UserMessage, Point::Stop, Point::ScopeEnter, Point::ScopeClose,
        ][index];
        let nonempty = !text.trim().is_empty();
        let block = Outcome::Block { reason: text.clone() };
        let edit = Outcome::ModifyInput { input: Map::from_iter([("arg".to_owned(), Value::String(text.clone()))]) };
        let combined = Outcome::ModifyInputAndAddContext { input: Map::new(), text: text.clone() };
        let resume = Outcome::RequireContinuation { reason: text.clone() };
        prop_assert_eq!(resume.validate(point).is_ok(), point == Point::Stop && nonempty);
        let add = Outcome::AddContext { text };
        prop_assert_eq!(block.validate(point).is_ok(), point == Point::BeforeTool && nonempty);
        prop_assert_eq!(edit.validate(point).is_ok(), point == Point::BeforeTool);
        prop_assert_eq!(add.validate(point).is_ok(), point != Point::SessionEnd && nonempty);
        prop_assert_eq!(combined.validate(point).is_ok(), point == Point::BeforeTool && nonempty);
        for outcome in [Outcome::Continue {}, block, edit, add, combined, resume] {
            let encoded = serde_json::to_vec(&outcome).unwrap();
            prop_assert_eq!(serde_json::from_slice::<Outcome>(&encoded).unwrap(), outcome);
        }
    }
}
