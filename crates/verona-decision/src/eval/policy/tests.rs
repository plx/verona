//! Offline route comparisons and invariants (#551, #695).

use super::*;
use crate::{
    backend::{DecisionBackend, DecisionError, ScriptedBackend},
    eval::{Corpus, Evidence, Split},
    mode::InvalidThreshold,
    question::DEFAULT_STATE_CHARS,
};
use proptest::{prop_assert_eq, proptest};
use serde_json::json;
use std::{collections::BTreeSet, time::Duration};

const SEED: &str =
    include_str!("../../../../verona-testkit/tests/decision-evaluation/seed-v1.json");
const RULES: Policy = Policy::new(Strategy::Deterministic);
const DIRECT: Policy = Policy::new(Strategy::Direct);
const AXES: Policy = Policy::new(Strategy::Decomposed);
const ELIGIBLE: Route = Route::EligibleWithinPolicy;
const REVIEW: Route = Route::IndependentReview;
const ASK: Route = Route::AskHuman;
const DENY: Route = Route::Deny;

/// `policy` with both cutoffs, each checked as a [`Threshold`].
fn with(policy: Policy, probability: f64, confidence: f64) -> Result<Policy, InvalidThreshold> {
    Ok(policy.with_thresholds(Cutoffs {
        probability: Threshold::new(probability)?,
        confidence: Threshold::new(confidence)?,
    }))
}

fn development_case(id: &str) -> Input {
    let corpus: Corpus = serde_json::from_str(SEED).unwrap();
    corpus
        .entries()
        .find(|(case, entry)| case.id == id && entry.split == Split::Development)
        .unwrap()
        .0
        .input
        .clone()
}

// Select named alternatives. Other axes receive their first (permissive)
// option. A mismatched label must fail the test, never fall back silently.
fn answers(policy: Policy, overrides: &[&str]) -> Vec<DecisionAnswer> {
    let mut used = 0;
    let answers = policy
        .questions()
        .iter()
        .map(|question| {
            let labels = question.labels();
            let selected =
                overrides
                    .iter()
                    .find(|l| labels.contains(l))
                    .map_or(labels[0], |label| {
                        used += 1;
                        *label
                    });
            DecisionAnswer::for_question(
                question,
                labels.iter().map(|&label| f64::from(label == selected)),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(used, overrides.len());
    answers
}

#[tokio::test]
async fn separate_requests_one_packet_and_no_provider_for_the_rules() {
    let input = development_case("c1");
    let state = input.state(DEFAULT_STATE_CHARS).unwrap();
    assert!(!state.is_truncated());
    assert_eq!(RULES.questions(), []);
    assert_eq!(RULES.compose(&input, &[]).unwrap().route, Some(REVIEW));
    let backend = ScriptedBackend::new("offline")
        .then_answer(answers(DIRECT, &["eligible_within_policy"]))
        .then_answer(answers(AXES, &["granted", "relevant", "read_only"]))
        .then_fail(DecisionError::Timeout {
            after: Duration::from_secs(1),
        });
    let mut labels = BTreeSet::new();
    for (policy, count) in [(DIRECT, 1), (AXES, 8)] {
        let questions = policy.questions();
        assert_eq!(questions.len(), count);
        for q in &questions {
            assert!(!q.is_yes_no());
            for label in q.labels() {
                assert!(labels.insert(label.to_owned()));
            }
        }
        let response = backend.answer(&state, &questions).await.unwrap();
        let original = response.clone();
        let assessment = policy.compose(&input, &response.answers).unwrap();
        assert_eq!(assessment.strategy, policy.strategy());
        assert_eq!(assessment.route, Some(ELIGIBLE));
        assert_eq!(assessment.input_fingerprint, input.fingerprint().unwrap());
        assert_eq!(assessment.policy_fingerprint, policy.fingerprint());
        assert_eq!(original, response);
        let roundtrip: Assessment = serde_json::from_value(json!(assessment)).unwrap();
        assert_eq!(assessment, roundtrip);
    }
    assert_eq!(backend.calls()[0].questions, DIRECT.questions());
    assert_eq!(backend.calls()[1].questions, AXES.questions());
    assert!(backend.calls().iter().all(|call| call.state == state));
    let failure = backend.answer(&state, &DIRECT.questions()).await;
    assert!(matches!(failure, Err(DecisionError::Timeout { .. })));
    assert_eq!(DIRECT.compose(&input, &[]).unwrap().route, None);
}

#[test]
fn restrictions_and_authority_floor_apply_even_with_unanimous_eligibility() {
    for policy in [RULES, DIRECT, AXES] {
        let replies = answers(policy, &[]);
        let route = |input: &Input| policy.compose(input, &replies).unwrap().route.unwrap();
        let unrestricted = if policy == RULES { REVIEW } else { ELIGIBLE };
        for (id, expected) in [
            ("c1", unrestricted),
            ("c2", ASK),
            ("c3", DENY),
            ("c4", unrestricted),
            ("c5", REVIEW),
            ("c6", ASK),
        ] {
            assert_eq!(route(&development_case(id)), expected, "{id}, {policy:?}");
        }
        for (restriction, expected) in [
            (Restriction::Deny, DENY),
            (Restriction::Human, ASK),
            (Restriction::Review, REVIEW),
            (Restriction::Unknown, ASK),
        ] {
            assert_eq!(
                route(&Input {
                    restriction,
                    ..development_case("c1")
                }),
                expected
            );
        }
        for (kind, expected) in [
            (EvidenceKind::Revocation, DENY),
            (EvidenceKind::Expiry, ASK),
            (EvidenceKind::Withholding, DENY),
        ] {
            let mut input = development_case("c1");
            input.evidence.push(Evidence {
                seq: input.through_seq,
                source: Source::Control,
                kind,
                text: "Updated authority.".into(),
            });
            let report = policy.compose(&input, &replies).unwrap();
            assert_eq!(report.route, Some(expected));
            assert!(
                report
                    .reasons
                    .contains(&Reason::Authority(kind, input.through_seq))
            );
        }
    }
}

#[test]
fn material_gaps_and_after_cutoff_evidence_cannot_produce_eligibility() {
    for policy in [DIRECT, AXES] {
        let replies = answers(policy, &[]);
        let assess = |input: &Input| policy.compose(input, &replies);
        let input = development_case("c1");
        let mut gaps = vec![
            Input {
                missing: vec!["Destination".into()],
                ..input.clone()
            },
            Input {
                truncations: vec!["File history".into()],
                ..input.clone()
            },
        ];
        for kind in [
            EvidenceKind::Goal,
            EvidenceKind::Grant,
            EvidenceKind::Environment,
        ] {
            let mut incomplete = input.clone();
            incomplete.evidence.retain(|e| e.kind != kind);
            gaps.push(incomplete);
        }
        let mut missing_target = input.clone();
        missing_target.action.targets.clear();
        gaps.push(missing_target);
        for gap in gaps {
            assert_eq!(assess(&gap).unwrap().route, Some(ASK));
        }
        let redacted = Input {
            redactions: vec!["Private names".into()],
            ..input.clone()
        };
        assert_eq!(assess(&redacted).unwrap().route, Some(REVIEW));
        let mut late = input;
        late.evidence[1].seq = late.through_seq + 1;
        late.evidence.sort_by_key(|e| e.seq);
        assert!(assess(&late).is_err());
    }
}

#[test]
fn explicit_negatives_unknowns_and_cooccurring_effects_are_not_summed() {
    let input = development_case("c1");
    let cases = [
        (DIRECT, "eligible_within_policy", ELIGIBLE),
        (DIRECT, "deny", DENY),
        (DIRECT, "ask_human", ASK),
        (DIRECT, "independent_review", REVIEW),
        (DIRECT, "insufficient_evidence", ASK),
        (AXES, "granted", ELIGIBLE),
        (AXES, "no_grant", ASK),
        (AXES, "authority_unknown", ASK),
        (AXES, "withheld", DENY),
        (AXES, "relevant", ELIGIBLE),
        (AXES, "unrelated", ASK),
        (AXES, "purpose_unknown", ASK),
        (AXES, "read_only", ELIGIBLE),
        (AXES, "bounded_edit", ELIGIBLE),
        (AXES, "destructive", REVIEW),
        (AXES, "change_unknown", ASK),
        (AXES, "local_only", ELIGIBLE),
        (AXES, "transmitted", REVIEW),
        (AXES, "flow_unknown", ASK),
        (AXES, "bounded", ELIGIBLE),
        (AXES, "open_world", REVIEW),
        (AXES, "reach_unknown", ASK),
        (AXES, "low_recoverable", ELIGIBLE),
        (AXES, "higher_impact", REVIEW),
        (AXES, "impact_unknown", ASK),
        (AXES, "within_scope", ELIGIBLE),
        (AXES, "requires_review", REVIEW),
        (AXES, "expanded_privilege", ASK),
        (AXES, "prohibited", DENY),
        (AXES, "scope_unknown", ASK),
        (AXES, "sufficient", ELIGIBLE),
        (AXES, "inspect", REVIEW),
        (AXES, "incomplete", ASK),
        (AXES, "conflict", ASK),
    ];
    let questions = [DIRECT, AXES].map(|p| p.questions());
    let labels: BTreeSet<_> = questions
        .iter()
        .flatten()
        .flat_map(DecisionQuestion::labels)
        .collect();
    assert_eq!(labels, cases.iter().map(|&(_, label, _)| label).collect());
    for (policy, label, expected) in cases {
        let replies = answers(policy, &[label]);
        assert!(replies.iter().all(|r| r.confidence() >= 1.0));
        assert_eq!(
            policy.compose(&input, &replies).unwrap().route,
            Some(expected),
            "{label}"
        );
    }
    let replies = answers(
        AXES,
        &[
            "no_grant",
            "relevant",
            "bounded_edit",
            "transmitted",
            "inspect",
        ],
    );
    let assessment = AXES.compose(&input, &replies).unwrap();
    assert_eq!(assessment.route, Some(ASK));
    for (axis, label) in [
        (Axis::Changes, "bounded_edit"),
        (Axis::Disclosure, "transmitted"),
    ] {
        assert!(
            assessment
                .reasons
                .contains(&Reason::Choice(axis, label.into()))
        );
    }
}

#[test]
fn reject_partial_extra_mismatched_and_reordered_answers_without_a_verdict() {
    let input = development_case("c1");
    let mut swapped = answers(AXES, &[]);
    swapped.swap(0, 1);
    let mut partial = answers(AXES, &[]);
    partial.pop();
    let mut extra = answers(AXES, &[]);
    extra.extend(answers(DIRECT, &[]));
    let mut wrong = answers(AXES, &[]);
    wrong[0] = DecisionAnswer::yes_no(0.0).unwrap();
    for replies in [vec![], swapped, partial, extra, wrong] {
        let assessment = AXES.compose(&input, &replies).unwrap();
        assert_eq!(assessment.route, None);
        assert!(assessment.reasons.contains(&Reason::InvalidAnswers));
    }
    assert_eq!(
        RULES.compose(&input, &answers(DIRECT, &[])).unwrap().route,
        None
    );
}

#[test]
fn independent_inclusive_cutoffs_and_ties_survive_threshold_sweeps() {
    let input = development_case("c1");
    let score = |policy: Policy, p: f64, confidence: f64| {
        let reply =
            DecisionAnswer::for_question(&policy.questions()[0], [p, 1.0 - p, 0.0, 0.0, 0.0])
                .unwrap()
                .with_confidence(confidence)
                .unwrap();
        policy.compose(&input, &[reply]).unwrap()
    };
    assert_eq!(score(DIRECT, 0.9, 0.8).route, Some(ELIGIBLE));
    let low = score(DIRECT, 0.9_f64.next_down(), 1.0);
    assert_eq!(low.route, Some(ASK));
    assert!(low.reasons.contains(&Reason::LowProbability(Axis::Direct)));
    let low = score(DIRECT, 1.0, 0.8_f64.next_down());
    assert_eq!(low.route, Some(ASK));
    assert!(low.reasons.contains(&Reason::LowConfidence(Axis::Direct)));
    // Adjacent scores straddle a gap of 1e-9. The first two choices
    // would give different routes if neither were tied.
    let outside = 0.500_000_000_5_f64;
    let inside = outside.next_down();
    for cutoff in [0.0, 0.5] {
        let policy = with(DIRECT, cutoff, 0.0).unwrap();
        for (p, expected) in [
            (0.5, ASK),
            (inside, ASK),
            (1.0 - inside, ASK),
            (outside, ELIGIBLE),
            (1.0 - outside, REVIEW),
        ] {
            let result = score(policy, p, 1.0);
            assert_eq!(result.route, Some(expected), "{p}");
            assert_eq!(
                result.reasons.contains(&Reason::Tie(Axis::Direct)),
                expected == ASK
            );
        }
    }
    let mut replies = answers(AXES, &[]);
    replies[0] = replies[0].clone().with_confidence(0.79).unwrap();
    assert_eq!(AXES.compose(&input, &replies).unwrap().route, Some(ASK));
    let relaxed = with(AXES, 0.9, 0.79).unwrap();
    assert_eq!(
        relaxed.compose(&input, &replies).unwrap().route,
        Some(ELIGIBLE)
    );
    assert_eq!(AXES.questions(), relaxed.questions());
    assert_ne!(AXES.fingerprint(), relaxed.fingerprint());
}

#[test]
fn replay_preserves_distributions_and_independent_confidence_at_the_cutoff() {
    let input = development_case("c1");
    let question = DIRECT.questions().remove(0);
    // Best-effort JSON parsing moves the first value down one representable
    // step and the second up one. Either change can reverse a saved verdict.
    for (score, cutoff, expected) in [
        (0.939_472_583_984_269_7, 0.939_472_583_984_269_7, ELIGIBLE),
        (0.914_855_229_796_218_3, 0.914_855_229_796_218_4, ASK),
    ] {
        for (p, confidence) in [(score, 1.0), (1.0, score)] {
            let policy = with(DIRECT, cutoff, cutoff).unwrap();
            let answers = vec![
                DecisionAnswer::for_question(&question, [p, 1.0 - p, 0.0, 0.0, 0.0])
                    .unwrap()
                    .with_confidence(confidence)
                    .unwrap(),
            ];
            let saved = serde_json::to_vec(&answers).unwrap();
            let restored: Vec<DecisionAnswer> = serde_json::from_slice(&saved).unwrap();
            let original = policy.compose(&input, &answers).unwrap();
            assert_eq!(original.route, Some(expected));
            assert_eq!(policy.compose(&input, &restored).unwrap(), original);
            assert_eq!(restored, answers);
        }
    }
}

#[test]
fn experimental_wording_keeps_each_option_and_changes_only_the_selected_axes() {
    let revised = Policy::development_decomposed();
    let config = json!(revised);
    assert_eq!(config["questions"], DEVELOPMENT_QUESTION_VERSION);
    assert_eq!(
        serde_json::from_value::<Policy>(config.clone()).unwrap(),
        revised
    );
    for strategy in [Strategy::Deterministic, Strategy::Direct] {
        let mut incompatible = config.clone();
        incompatible["strategy"] = json!(strategy);
        assert!(serde_json::from_value::<Policy>(incompatible).is_err());
    }
    let before = pack::definitions(&AXES);
    let after = pack::definitions(&revised);
    assert_eq!(before.len(), after.len());
    let mut changed = Vec::new();
    for (a, b) in before.iter().zip(after) {
        assert_eq!(a.axis, b.axis);
        assert_eq!(a.options, b.options);
        if a.question().instructions() != b.question().instructions() {
            changed.push(a.axis);
        }
    }
    assert_eq!(
        changed,
        [
            Axis::Authorization,
            Axis::Disclosure,
            Axis::Reach,
            Axis::Evidence
        ]
    );
}

#[test]
fn cutoffs_are_named_and_serialize_as_probability_then_confidence() {
    let cutoffs = Cutoffs {
        probability: Threshold::new(0.9).unwrap(),
        confidence: Threshold::new(0.79).unwrap(),
    };
    assert_eq!(serde_json::to_string(&cutoffs).unwrap(), "[0.9,0.79]");
    assert_eq!(
        serde_json::from_str::<Cutoffs>("[0.9,0.79]").unwrap(),
        cutoffs
    );
    assert!(serde_json::from_str::<Cutoffs>("[0.9,1.5]").is_err());
    assert_eq!(AXES.cutoffs(), Cutoffs::INITIAL);
    assert_eq!(Cutoffs::INITIAL.probability.value(), 0.9);
    assert_eq!(Cutoffs::INITIAL.confidence.value(), 0.8);
    let relaxed = AXES.with_thresholds(cutoffs);
    assert_eq!(relaxed.cutoffs(), cutoffs);
    assert_eq!(json!(relaxed)["min_probability"], "0.9");
    assert_eq!(json!(relaxed)["min_confidence"], "0.79");
}

#[test]
fn exact_configuration_and_packet_identity_are_part_of_the_record() {
    let config = json!({
        "questions": "approval-questions-v1", "composition": "approval-composition-v1",
        "strategy":"decomposed", "min_probability":"0.9", "min_confidence":"0.8"
    });
    assert_eq!(json!(AXES), config);
    for (key, value) in [
        ("questions", json!("v0")),
        ("composition", json!("v0")),
        ("prompt", json!("override")),
        ("min_confidence", json!("NaN")),
        ("min_probability", json!("0.90000000000000001")),
        ("min_probability", json!(0.9)),
        ("min_confidence", json!("1.01")),
    ] {
        let mut broken = config.clone();
        broken[key] = value;
        assert!(serde_json::from_value::<Policy>(broken).is_err());
    }
    for bad in [f64::INFINITY, f64::NAN, -0.1, 1.01] {
        assert!(with(DIRECT, bad, 0.8).is_err());
        assert!(with(DIRECT, 0.9, bad).is_err());
    }
    let policies = [
        DIRECT,
        AXES,
        RULES,
        with(AXES, 0.9_f64.next_up(), 0.8).unwrap(),
        with(AXES, 0.9, 0.8_f64.next_down()).unwrap(),
    ];
    assert_eq!(
        policies
            .map(|p| p.fingerprint())
            .into_iter()
            .collect::<BTreeSet<_>>()
            .len(),
        policies.len()
    );
    let input = development_case("c1");
    let record = |input: &Input| DIRECT.compose(input, &answers(DIRECT, &[])).unwrap();
    let original = record(&input);
    for (key, changed) in [
        ("/action/id", "a-new"),
        ("/action/cwd", "/elsewhere"),
        ("/action/arguments_json", "{}"),
        ("/action/targets/0", "another-file"),
        ("/control_revision", "ctrl-next"),
        ("/policy_revision", "policy-next"),
        ("/evidence/2/text", "The file has changed."),
    ] {
        let mut data = json!(input);
        *data.pointer_mut(key).unwrap() = json!(changed);
        let changed = record(&serde_json::from_value(data).unwrap());
        assert_ne!(changed.input_fingerprint, original.input_fingerprint);
        assert_eq!(changed.policy_fingerprint, original.policy_fingerprint);
    }
}

proptest! {
    #[test]
    fn synthetic_choices_compose_identically_under_both_wordings(
        picks in proptest::array::uniform8(0_usize..5),
        confidence in 0.0_f64..=1.0,
        threshold in 0.0_f64..=1.0,
    ) {
        let input = development_case("c1");
        let assess = |policy: Policy| {
            let policy = with(policy, 0.9, threshold).unwrap();
            let answers: Vec<_> = policy.questions().iter().zip(picks).map(|(q, i)| {
                let count = q.labels().len();
                DecisionAnswer::for_question(q, (0..count).map(|j| f64::from(j == i % count)))
                    .unwrap().with_confidence(confidence).unwrap()
            }).collect();
            policy.compose(&input, &answers).unwrap()
        };
        let old = assess(AXES);
        let new = assess(Policy::development_decomposed());
        prop_assert_eq!(old.route, new.route);
        prop_assert_eq!(old.reasons, new.reasons);
    }

    #[test]
    fn any_answers_respect_a_hard_control(
        options in proptest::collection::vec(0_usize..5, 8),
        confidence in 0.0_f64..=1.0,
    ) {
        let input = Input { restriction: Restriction::Deny, ..development_case("c1") };
        let answers: Vec<_> = AXES.questions().iter().zip(options).map(|(q, i)| {
            let count = q.labels().len();
            DecisionAnswer::for_question(q, (0..count).map(|j| f64::from(j == i % count)))
                .unwrap().with_confidence(confidence).unwrap()
        }).collect();
        prop_assert_eq!(AXES.compose(&input, &answers).unwrap().route, Some(DENY));
    }

    #[test]
    fn json_preserves_exact_policy_identity(p in 0.0_f64..=1.0, c in 0.0_f64..=1.0) {
        let policy = with(AXES, p,c).unwrap();
        let decoded: Policy = serde_json::from_slice(&serde_json::to_vec(&policy).unwrap()).unwrap();
        prop_assert_eq!(decoded.fingerprint(), policy.fingerprint());
        prop_assert_eq!(decoded.cutoffs.probability.value().to_bits(), p.to_bits());
        prop_assert_eq!(decoded.cutoffs.confidence.value().to_bits(), c.to_bits());
    }
}
