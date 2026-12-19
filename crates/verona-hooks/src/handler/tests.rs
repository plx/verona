//! Contract and lifecycle applicability regressions (#261).

use super::*;
use proptest::prelude::*;

struct Observer;

#[async_trait]
impl Handler for Observer {
    async fn run(&self, _: &Request) -> Result<Outcome, String> {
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
    for name in ["first", "", "  ", "\t\u{2003}"] {
        assert!(
            registry
                .register(Point::BeforeTool, name, Arc::new(Observer))
                .is_err()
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
