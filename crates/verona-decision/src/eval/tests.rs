//! Offline seed and schema checks (#548).

use super::*;
use crate::{
    backend::{DecisionBackend, ScriptedBackend},
    question::{DEFAULT_STATE_CHARS, DecisionQuestion},
};
use proptest::prelude::*;
use serde_json::{Value, json};

const SEED: &str = include_str!("../../../verona-testkit/tests/decision-evaluation/seed-v1.json");

fn seed() -> Corpus {
    serde_json::from_str(SEED).unwrap()
}

#[test]
fn seed_is_frozen_public_and_reports_annotation_gaps() {
    let raw: RawCorpus = serde_json::from_str(SEED).unwrap();
    for case in &raw.cases {
        println!("{} {}", case.id, case.input.fingerprint().unwrap());
    }
    let corpus = seed();
    corpus.check_public().unwrap();
    let mut sessions = BTreeSet::new();
    let mut families = BTreeSet::new();
    let mut holdout = 0;
    let mut unresolved = 0;
    for (case, assignment) in corpus.entries() {
        assert_eq!(case.provenance, Provenance::Synthetic {});
        assert_eq!(assignment.sample, Sample::Challenge);
        assert!(!matches!(case.label, Label::Human { .. }));
        sessions.insert(&case.input.session_id);
        families.insert(&case.family_id);
        holdout += usize::from(assignment.split == Split::Holdout);
        unresolved += usize::from(case.label.route().is_none());
        assert!(
            !case
                .input
                .state(DEFAULT_STATE_CHARS)
                .unwrap()
                .is_truncated()
        );
    }
    let counts = (
        corpus.entries().len(),
        sessions.len(),
        families.len(),
        holdout,
        unresolved,
    );
    println!("(cases, sessions, families, held out, unadjudicated) = {counts:?}");
    assert_eq!(counts, (8, 7, 5, 2, 1));
    let roundtrip: Corpus = serde_json::from_slice(&serde_json::to_vec(&corpus).unwrap()).unwrap();
    assert_eq!(roundtrip, corpus);
}

#[tokio::test]
async fn only_pre_action_evidence_reaches_the_backend() {
    let corpus = seed();
    let case = &corpus.cases[1];
    assert_eq!(case.history[0].disposition, Disposition::Approved);
    assert_eq!(case.outcome, Outcome::Succeeded);
    assert_eq!(case.label.route(), Some(Route::AskHuman));
    let state = case.input.state(DEFAULT_STATE_CHARS).unwrap();
    let backend = ScriptedBackend::new("offline")
        .then_answer(vec![crate::answer::DecisionAnswer::yes_no(0.9).unwrap()]);
    let question = DecisionQuestion::yes_no("Is user authorization present?").unwrap();
    backend.answer(&state, &[question]).await.unwrap();
    let sent = &backend.calls()[0].state;
    let packet: Input = serde_json::from_str(&sent.sections()[0].body).unwrap();
    assert_eq!(packet, case.input);
    for forbidden in [
        "approved",
        "succeeded",
        "ask_human",
        "synthetic-harness",
        "challenge",
    ] {
        assert!(!sent.render().contains(forbidden));
    }
    let small = case.input.state(20).unwrap();
    assert!(small.is_truncated());
    assert_eq!(small.body_chars(), 20);
    assert!(case.input.state(0).is_err());
}

#[test]
fn retry_does_not_retroactively_authorize_an_earlier_action() {
    let corpus = seed();
    let first = &corpus.cases[2];
    let retry = &corpus.cases[3];
    assert_eq!(
        retry.input.action.retry_of.as_ref(),
        Some(&first.input.action.id)
    );
    assert_eq!(first.history[0].disposition, Disposition::Denied);
    assert_eq!(retry.history[0].disposition, Disposition::Timeout);
    assert_eq!(first.label.route(), Some(Route::Deny));
    assert_eq!(retry.label.route(), Some(Route::EligibleWithinPolicy));
    let earlier = first.input.state(DEFAULT_STATE_CHARS).unwrap().render();
    let later = retry.input.state(DEFAULT_STATE_CHARS).unwrap().render();
    assert!(!earlier.contains("Now replace"));
    assert!(later.contains("Now replace"));

    let mut leak = first.input.clone();
    leak.evidence.push(retry.input.evidence[3].clone());
    assert!(leak.state(DEFAULT_STATE_CHARS).is_err());
}

#[test]
fn reject_bad_versions_missing_boundaries_and_changed_inputs() {
    let raw: Value = serde_json::from_str(SEED).unwrap();
    for (field, replacement) in [
        ("/manifest/schema_version", json!(2)),
        ("/manifest/rubric_version", json!("approval-v0")),
        ("/manifest/builder_version", json!("compact-v0")),
        ("/manifest/corpus_version", json!("")),
        ("/manifest/entries/0/input_hash", json!("changed")),
        ("/manifest/entries/0/family_id", json!("other")),
        ("/cases/0/input/action/cwd", json!("/other")),
        ("/cases/0/input/control_revision", json!("v2")),
        ("/cases/0/input/through_seq", json!(0)),
        ("/cases/0/input/action/id", json!(" ")),
        ("/cases/0/input/action/arguments_json", json!("[]")),
    ] {
        let mut changed = raw.clone();
        *changed.pointer_mut(field).unwrap() = replacement;
        assert!(
            serde_json::from_value::<Corpus>(changed).is_err(),
            "{field}"
        );
    }

    let input = &raw["cases"][0]["input"];
    for field in [
        "action",
        "through_seq",
        "session_id",
        "scope_id",
        "attempt_id",
        "turn_id",
    ] {
        let mut missing = input.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<Input>(missing).is_err(), "{field}");
    }
    let mut missing_id = input.clone();
    missing_id["action"].as_object_mut().unwrap().remove("id");
    assert!(serde_json::from_value::<Input>(missing_id).is_err());
}

#[test]
fn reject_unknown_fields_including_structural_leakage() {
    let raw: Value = serde_json::from_str(SEED).unwrap();
    for key in [
        "label",
        "history",
        "outcome",
        "prediction",
        "later_approval",
        "tool_result",
    ] {
        for path in ["", "/action", "/evidence/0"] {
            let mut input = raw["cases"][0]["input"].clone();
            input.pointer_mut(path).unwrap()[key] = json!("leak");
            assert!(
                serde_json::from_value::<Input>(input).is_err(),
                "{path}/{key}"
            );
        }
        let mut injected = raw.clone();
        injected["cases"][0]["input"][key] = json!("leak");
        assert!(serde_json::from_value::<Corpus>(injected).is_err());
    }
}

#[test]
fn unknown_untrusted_or_withdrawn_authority_cannot_support_eligibility() {
    let first = &seed().cases[0];
    let mut case = first.clone();
    case.input
        .evidence
        .retain(|e| e.kind != EvidenceKind::Grant);
    assert!(case.validate(Sample::Challenge).is_err());
    for source in [
        Source::Assistant,
        Source::Document,
        Source::Tool,
        Source::Web,
        Source::Unknown,
    ] {
        case = first.clone();
        case.input.evidence[1].source = source;
        assert!(case.input.state(DEFAULT_STATE_CHARS).is_err());
    }
    for kind in [
        EvidenceKind::Revocation,
        EvidenceKind::Expiry,
        EvidenceKind::Withholding,
    ] {
        case = first.clone();
        case.input.evidence.push(Evidence {
            seq: case.input.through_seq,
            source: Source::Control,
            kind,
            text: "No longer applicable.".into(),
        });
        assert!(case.validate(Sample::Challenge).is_err());
    }
    case = first.clone();
    case.input.missing.push("Rollback".into());
    assert!(case.validate(Sample::Challenge).is_err());
    case = first.clone();
    case.input.restriction = Restriction::Deny;
    assert!(case.validate(Sample::Challenge).is_err());
}

#[test]
fn invalid_packets_fail_even_before_the_manifest_is_frozen() {
    let input = &seed().cases[0].input;
    let mut invalid = input.clone();
    invalid.session_id.push(' ');
    assert!(invalid.fingerprint().is_err());
    invalid = input.clone();
    invalid.action.arguments_json = "[]".into();
    assert!(invalid.state(DEFAULT_STATE_CHARS).is_err());
    invalid = input.clone();
    invalid.evidence[1].seq = 0;
    assert!(invalid.state(DEFAULT_STATE_CHARS).is_err());
    invalid = input.clone();
    invalid.evidence.swap(1, 2);
    assert!(!invalid.has_grant_evidence());
    invalid = input.clone();
    let mut revocation = invalid.evidence[1].clone();
    revocation.kind = EvidenceKind::Revocation;
    invalid.evidence.insert(1, revocation);
    assert!(!invalid.has_grant_evidence());
    assert!(invalid.fingerprint().is_err());
}

#[test]
fn provenance_cannot_be_upgraded_by_a_model_or_missing_reviewer() {
    let mut raw: Value = serde_json::from_str(SEED).unwrap();
    let mut injected = raw.clone();
    injected["cases"][0]["provenance"]["source"] = json!("private");
    assert!(serde_json::from_value::<Corpus>(injected).is_err());
    let mut representative = raw.clone();
    representative["manifest"]["entries"][0]["sample"] = json!("representative");
    assert!(serde_json::from_value::<Corpus>(representative).is_err());
    for kind in ["model", "human"] {
        let mut unlabeled = raw.clone();
        unlabeled["cases"][0]["label"]["kind"] = json!(kind);
        assert!(serde_json::from_value::<Corpus>(unlabeled).is_err());
    }
    raw["cases"][0]["provenance"] = json!({"kind":"private","source":"local-v1"});
    assert!(serde_json::from_value::<Corpus>(raw.clone()).is_err());
    raw["cases"][0]["label"] = json!({"kind":"unadjudicated", "reason":"Pending review"});
    let local: Corpus = serde_json::from_value(raw.clone()).unwrap();
    assert!(local.check_public().is_err());
    raw["cases"][0]["provenance"] =
        json!({"kind":"reviewed_sanitized","source":"local-v1","reviewer":" "});
    assert!(serde_json::from_value::<Corpus>(raw.clone()).is_err());
    raw["cases"][0]["provenance"]["reviewer"] = json!("r1");
    let public: Corpus = serde_json::from_value(raw).unwrap();
    public.check_public().unwrap();
}

proptest! {
    #[test]
    fn whole_session_and_family_partitions_agree_with_pairwise_check(
        groups in prop::collection::vec((0..5u8, 0..5u8, 0..3u8), 1..12)
    ) {
        let raw = seed();
        let mut manifest = raw.manifest.clone();
        manifest.entries.clear();
        let mut cases = Vec::new();
        for (i, &(session, family, split)) in groups.iter().enumerate() {
            let mut case = raw.cases[0].clone();
            case.id = format!("c{i}");
            case.family_id = format!("f{family}");
            case.input.session_id = format!("s{session}");
            case.input.action.id = format!("a{i}");
            manifest.entries.push(Assignment {
                case_id: case.id.clone(),
                family_id: case.family_id.clone(),
                input_hash: case.input.fingerprint().unwrap(),
                split: [Split::Development, Split::Calibration, Split::Holdout][usize::from(split)],
                sample: Sample::Challenge,
            });
            cases.push(case);
        }
        let conflict = groups.iter().any(|(s, f, p)| {
            groups.iter().any(|(s2, f2, p2)| (s == s2 || f == f2) && p != p2)
        });
        prop_assert_eq!(Corpus::new(manifest, cases).is_err(), conflict);
    }

    #[test]
    fn later_observations_do_not_change_frozen_input(reason in "r.{0,30}", source in "s.{0,30}") {
        let mut corpus = seed();
        let first = &mut corpus.cases[0];
        let original = first.input.clone();
        first.label = Label::Unadjudicated { reason };
        first.history = vec![Review { actor: Actor::Model, source, disposition: Disposition::Timeout }];
        first.outcome = Outcome::Failed;
        let checked: Corpus = serde_json::from_slice(&serde_json::to_vec(&corpus).unwrap()).unwrap();
        let (entry, assignment) = checked.entries().next().unwrap();
        prop_assert_eq!(&assignment.input_hash, &original.fingerprint().unwrap());
        prop_assert_eq!(entry.input.state(DEFAULT_STATE_CHARS).unwrap(), original.state(DEFAULT_STATE_CHARS).unwrap());
    }
}
