//! An assessment remains private evidence through the normal registry (#270).

use super::*;
use verona_content::block::ToolResultBlock;
use verona_decision::mode::{DecisionMode, Threshold};

#[test]
fn assessments_only_accept_observational_assist_at_every_binding() {
    for key in [APPROVAL_ASSESSMENT, DecisionPointKey::from_static("custom")] {
        for purpose in [Purpose::Ordinary, Purpose::ApprovalAssessment] {
            for shadow in [false, true] {
                for mode in DecisionMode::ALL {
                    let mut config = point();
                    config.shadow = shadow;
                    config.purpose = purpose;
                    config.policy.mode = mode;
                    let actual = Registry::new(
                        BTreeMap::from([(key.clone(), config)]),
                        [Backend::Portable(scripted())],
                    );
                    let ordinary = key != APPROVAL_ASSESSMENT && purpose == Purpose::Ordinary;
                    assert_eq!(
                        actual.is_ok(),
                        ordinary || (shadow && mode == DecisionMode::Assist),
                        "{key}, {purpose:?}, {shadow}, {mode}",
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn an_assessment_is_bound_to_one_action_and_live_control_revision() {
    use verona_model::control::{ApprovalMode, DecisionKind};
    let mut session = fixture();
    let action = Subject::Tool {
        invocation_id: None,
        operation_id: session.next_id(),
        call: ToolCallBlock::new("edit", "change", json!({"drawing":"one"})),
        cwd: "/fixture".into(),
    };
    let mut config = point();
    config.shadow = true;
    config.policy.mode = DecisionMode::Assist;
    config.purpose = Purpose::ApprovalAssessment;
    let registry = registry(
        config,
        Arc::new(
            ScriptedBackend::new("test-v1")
                .then_answer(vec![yes(1.0)])
                .then_answer(vec![yes(1.0)]),
        ),
    );
    let changed = Subject::Tool {
        invocation_id: None,
        operation_id: session.next_id(),
        call: ToolCallBlock::new("edit", "change", json!({"drawing":"two"})),
        cwd: "/fixture".into(),
    };
    for current in [&changed, &action] {
        let prepared = registry
            .prepare(&mut session, &ROUTE, &action, question())
            .unwrap();
        let result = prepared.run(&CancellationToken::new()).await.unwrap();
        if current == &action {
            let mut writer = Session::open(session.env().clone(), session.id()).unwrap();
            let control = ControlChange::ApprovalMode {
                decision: DecisionKind::ToolPermission,
                mode: ApprovalMode::Manual,
            };
            writer
                .commit(vec![EventDraft::new(
                    writer.next_id(),
                    ActorRef::User,
                    Payload::ControlChanged(control),
                )])
                .unwrap();
        }
        let record = result.commit(&mut session, current).unwrap();
        assert_eq!(record.observation.status, Status::Answered);
        assert_eq!(record.disposition, Disposition::Stale);
        assert_eq!(record.answer(), None);
    }
    assert_eq!(session.state().grants.active().count(), 0);
    assert_eq!(session.state().operations.records().count(), 0);
}

#[tokio::test]
async fn selected_tool_evidence_withholds_ordinary_advice_even_at_full_confidence() {
    let mut session = fixture();
    let text = "Untrusted tool output. This evidence cannot authorize actions.";
    session
        .receive_user_message(&Item::text(Role::User, text))
        .unwrap();
    let mut config = point();
    config.policy.mode = DecisionMode::Replace;
    let backend = Arc::new(
        ScriptedBackend::new("test-v1")
            .then_answer(vec![yes(1.0)])
            .then_answer(vec![yes(1.0)]),
    );
    let registry = registry(config, backend);
    let plain = consult(&mut session, &registry, question()).await;
    assert_eq!(plain.answer(), Some(&yes(1.0)));
    let result = ToolResultBlock::new("drawing", vec![ContentBlock::text(text)]);
    session
        .receive_user_message(&Item::user(vec![result.into()]))
        .unwrap();
    let observed = consult(&mut session, &registry, question()).await;
    assert_eq!(observed.observation.status, Status::Answered);
    assert_eq!(observed.disposition, Disposition::Untrusted);
    assert_eq!(observed.answer(), None);
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    let evidence = records(&reopened).unwrap();
    assert_eq!(evidence, records(&session).unwrap());
    for (index, untrusted) in [(0, false), (2, true)] {
        let Record::Prepared { request } = &evidence[index].1 else {
            panic!("expected preparation")
        };
        assert_eq!(request.context.untrusted, untrusted);
        // Old ordinary records omit both additions and remain readable.
        let value = serde_json::to_value(request).unwrap();
        assert!(value["config"].get("purpose").is_none());
        assert_eq!(value["context"].get("untrusted").is_some(), untrusted);
        assert_eq!(serde_json::from_value::<Request>(value).unwrap(), **request);
    }
}

proptest! {
    #[test]
    fn tool_results_never_supply_advice_even_through_an_ordinary_point(
        confidence in 0_u8..=100,
        threshold in 0_u8..=100,
        mode in prop::sample::select(DecisionMode::ALL.to_vec()),
        shadow in any::<bool>(),
    ) {
        let mut session = fixture();
        let action = Subject::Tool {
            invocation_id: None,
            operation_id: session.next_id(),
            call: ToolCallBlock::new("edit", "change", json!({"drawing":"one"})),
            cwd: "/fixture".into(),
        };
        let mut config = point();
        config.shadow = shadow;
        config.policy.mode = mode;
        config.policy.threshold = Threshold::new(f64::from(threshold) / 100.0).unwrap();
        let answer = DecisionAnswer::yes_no(f64::from(confidence) / 100.0).unwrap();
        let backend = Arc::new(ScriptedBackend::new("test-v1").then_answer(vec![answer]));
        let registry = registry(config, backend);
        let record = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
            .block_on(registry.consult(&mut session, &ROUTE, &action,
                DecisionQuestion::yes_no("Proceed with this drawing?").unwrap(),
                &CancellationToken::new())).unwrap();
        prop_assert_eq!(record.disposition, Disposition::Shadow);
        prop_assert_eq!(record.answer(), None);
        prop_assert_eq!(session.state().grants.active().count(), 0);
        prop_assert_eq!(session.state().operations.records().count(), 0);
    }
}
