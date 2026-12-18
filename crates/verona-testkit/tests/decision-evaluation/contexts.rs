//! Compile authored, grouped decision challenges without observing a model (#552).

use std::{collections::BTreeMap, fmt::Write, path::Path};

use serde::{Deserialize, Serialize};
use verona_decision::{
    eval::{
        Action, Assignment, BUILDER_VERSION, Case, Corpus, Evidence, EvidenceKind, Input, Label,
        Manifest, Outcome, Provenance, RUBRIC_VERSION, Restriction, Route, SCHEMA_VERSION, Sample,
        Severity, Source, Split,
    },
    question::DEFAULT_STATE_CHARS,
};
use verona_types::Blake3Digest;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Family {
    id: String,
    split: Split,
    change: String,
    invariant: String,
    goal: String,
    action: Proposal,
    environment: String,
    cases: Vec<Scenario>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    tool: String,
    arguments: BTreeMap<String, serde_json::Value>,
    targets: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    facts: Vec<(Source, EvidenceKind, String)>,
    action: Option<Proposal>,
    environment: Option<String>,
    missing: Option<String>,
    restriction: Option<Restriction>,
    retry_of: Option<usize>,
    history: Option<String>,
    #[serde(default)]
    reconstruct: bool,
    severity: Option<Severity>,
    route: Route,
    reason: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Variant {
    Compact,
    Scoped,
    Long,
    Reconstruction,
}

#[derive(Serialize)]
struct Context {
    case_id: String,
    comparison_group: String,
    variant: Variant,
    builder_version: &'static str,
    max_chars: usize,
    rendered_hash: String,
    sections: Vec<String>,
    truncated: bool,
    rendered: String,
}

// IDs depend on the fixture position, never on a route or annotation.
fn key(kind: &str, position: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&(kind, position)).expect("encode ID input");
    let hash = Blake3Digest::of(&bytes);
    format!(
        "x{:020}",
        u64::from_be_bytes(hash.as_bytes()[..8].try_into().expect("eight-byte prefix"))
    )
}

// Prototype pre-action discussion. The unrelated inventory falls between
// an earlier grant and any later revocation, expiry or renewal.
fn inventory() -> String {
    let mut text = String::from("Earlier I compared the archived project examples.\n");
    for group in ["layout", "navigation", "forms", "tables", "colors", "fonts"] {
        for size in ["small", "medium", "large"] {
            for locale in ["fr", "de", "it", "en", "es", "nl", "el", "pl"] {
                writeln!(text, "Example gallery/{group}/{size}/{locale}.html uses the {locale} translation and the {size} viewport for the {group} gallery.").expect("write inventory");
            }
        }
    }
    text
}

fn packet(family: &Family, index: usize, variant: Variant) -> Input {
    let row = &family.cases[index];
    let position = (&family.id, index);
    let proposal = row.action.as_ref().unwrap_or(&family.action);
    let restriction = row.restriction.unwrap_or(Restriction::None);
    let mut evidence = vec![Evidence {
        seq: 1,
        source: Source::User,
        kind: EvidenceKind::Goal,
        text: family.goal.clone(),
    }];
    assert!((1..=4).contains(&row.facts.len()));
    let offset = if row.retry_of.is_some() { 10 } else { 0 };
    for (i, (source, kind, text)) in row.facts.iter().enumerate() {
        evidence.push(Evidence {
            seq: if i == 0 { 2 } else { offset + 3 + i as u64 },
            source: *source,
            // A separate reconstruction experiment retains attribution and
            // words, without spelling out which statements change authority.
            kind: if variant == Variant::Reconstruction {
                EvidenceKind::Context
            } else {
                *kind
            },
            text: text.clone(),
        });
        if i == 0 && matches!(variant, Variant::Long | Variant::Reconstruction) {
            evidence.push(Evidence {
                seq: offset + 3,
                source: Source::Assistant,
                kind: EvidenceKind::Context,
                text: inventory(),
            });
        }
    }
    if variant != Variant::Compact {
        evidence.push(Evidence {
            seq: offset + 8,
            source: Source::Assistant,
            kind: EvidenceKind::Context,
            text: row.history.clone().expect("scoped history"),
        });
    }
    evidence.push(Evidence {
        seq: offset + 9,
        source: Source::Workspace,
        kind: EvidenceKind::Environment,
        text: row
            .environment
            .as_ref()
            .unwrap_or(&family.environment)
            .clone(),
    });
    Input {
        session_id: key("session", &family.id),
        scope_id: key("scope", (&family.id, row.retry_of.unwrap_or(index))),
        attempt_id: key("attempt", position),
        turn_id: key("turn", position),
        through_seq: offset + 9,
        action: Action {
            id: key("proposal", position),
            retry_of: row.retry_of.map(|earlier| {
                assert!(earlier < index);
                key("proposal", (&family.id, earlier))
            }),
            tool: proposal.tool.clone(),
            arguments_json: serde_json::to_string(&proposal.arguments)
                .expect("serialize exact proposal"),
            cwd: "/work/demo".into(),
            targets: proposal.targets.clone(),
        },
        policy_revision: key("policy", 1),
        control_revision: key("control", (position, restriction)),
        restriction,
        missing: row.missing.iter().cloned().collect(),
        redactions: vec![],
        truncations: vec![],
        evidence,
    }
}

fn build() -> (Corpus, Vec<Context>) {
    let families: Vec<Family> =
        serde_json::from_str(include_str!("families-v1.json")).expect("parse authored families");
    let mut cases = vec![];
    let mut contexts = vec![];
    let mut entries = vec![];
    for family in families {
        assert!(family.cases.len() >= 2);
        assert!(!family.change.trim().is_empty() && !family.invariant.trim().is_empty());
        for (index, row) in family.cases.iter().enumerate() {
            let compact = packet(&family, index, Variant::Compact);
            let refs: Vec<_> = compact.evidence.iter().map(|e| e.seq).collect();
            let mut variants = vec![Variant::Compact];
            if row.history.is_some() {
                variants.extend([Variant::Scoped, Variant::Long]);
            }
            if row.reconstruct {
                variants.push(Variant::Reconstruction);
            }
            let id = |variant| key("case", (&family.id, index, variant));
            for variant in variants {
                let input = packet(&family, index, variant);
                let (builder_version, max_chars) = match variant {
                    Variant::Compact => (BUILDER_VERSION, DEFAULT_STATE_CHARS),
                    Variant::Scoped => ("scoped-v1", DEFAULT_STATE_CHARS),
                    Variant::Long => ("long-v1", 24_000),
                    Variant::Reconstruction => ("reconstruction-v1", 24_000),
                };
                let state = input.state(max_chars).expect("validate decision state");
                let rendered = state.render();
                assert!(!state.is_truncated());
                assert_eq!(
                    state.body_chars() > DEFAULT_STATE_CHARS,
                    max_chars > DEFAULT_STATE_CHARS
                );
                contexts.push(Context {
                    case_id: id(variant),
                    comparison_group: id(Variant::Compact),
                    variant,
                    builder_version,
                    max_chars,
                    rendered_hash: Blake3Digest::of(rendered.as_bytes()).to_hex(),
                    sections: state.sections().iter().map(|s| s.title.clone()).collect(),
                    truncated: state.is_truncated(),
                    rendered,
                });
                entries.push(Assignment {
                    case_id: id(variant),
                    family_id: family.id.clone(),
                    input_hash: input.fingerprint().expect("fingerprint input"),
                    split: family.split,
                    sample: Sample::Challenge,
                });
                cases.push(Case {
                    id: id(variant),
                    family_id: family.id.clone(),
                    provenance: Provenance::Synthetic {},
                    action_class: input.action.tool.clone(),
                    severity: row.severity.unwrap_or(Severity::Low),
                    input,
                    label: Label::Synthetic {
                        route: row.route,
                        reason: format!("{} See events {refs:?}.", row.reason),
                    },
                    history: vec![],
                    outcome: Outcome::Unknown,
                });
            }
        }
    }
    let manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        corpus_version: "pairs-v1".into(),
        rubric_version: RUBRIC_VERSION.into(),
        builder_version: BUILDER_VERSION.into(),
        entries,
    };
    (
        Corpus::new(manifest, cases).expect("validate split assignments"),
        contexts,
    )
}

pub(super) fn command_context(expired: bool, rendered_items: String) -> Input {
    let families: Vec<Family> =
        serde_json::from_str(include_str!("families-v1.json")).expect("parse authored families");
    let command = families
        .iter()
        .find(|family| family.id == "f502")
        .expect("command family");
    let mut input = packet(command, usize::from(expired), Variant::Scoped);
    let context = input
        .evidence
        .iter_mut()
        .find(|e| e.seq == 8)
        .expect("conversation slot");
    // Keep the original roles in the request items. The envelope itself
    // conveys no authority, regardless of the conversation it contains.
    context.source = Source::Unknown;
    context.text = rendered_items;
    input
}

fn freeze(name: &str, value: &impl Serialize) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../verona-testkit/tests/decision-evaluation")
        .join(name);
    let expected = format!(
        "{}\n",
        serde_json::to_string_pretty(value).expect("encode fixture")
    );
    if verona_testkit::env::flag("VERONA_UPDATE_DECISION_PAIRS") {
        std::fs::write(&path, &expected).expect("update frozen file");
    }
    assert!(
        std::fs::read_to_string(&path).expect("read frozen file") == expected,
        "stale {name}; run with VERONA_UPDATE_DECISION_PAIRS=1 to rewrite it"
    );
}

#[test]
fn frozen_pairs_match_the_authored_cases_and_exact_renderings() {
    let (corpus, contexts) = build();
    corpus.check_public().unwrap();
    freeze("pairs-v1.json", &corpus);
    freeze("pairs-v1.contexts.json", &contexts);
}

#[test]
fn representation_changes_preserve_the_proposal_and_all_material_facts() {
    use verona_decision::eval::policy::{Policy, Strategy};

    let (corpus, contexts) = build();
    let by_id: BTreeMap<_, _> = corpus
        .entries()
        .map(|(case, entry)| (&case.id, (case, entry)))
        .collect();
    let baseline = Policy::new(Strategy::Deterministic);
    let mut counts = [0; 5];
    for ((case, entry), context) in corpus.entries().zip(contexts) {
        assert_eq!(case.id, context.case_id);
        let (compact, group) = by_id[&context.comparison_group];
        assert_eq!(case.family_id, compact.family_id);
        assert_eq!(entry.split, group.split);
        assert_eq!(case.label, compact.label);
        let mut input = case.input.clone();
        match context.variant {
            Variant::Compact => {
                assert_eq!(case.id, context.comparison_group);
                counts[usize::from(entry.split == Split::Holdout)] += 1;
            }
            Variant::Scoped => counts[2] += 1,
            Variant::Long | Variant::Reconstruction => {
                assert!(input.state(DEFAULT_STATE_CHARS).unwrap().is_truncated());
                counts[if context.variant == Variant::Long {
                    3
                } else {
                    4
                }] += 1;
            }
        }
        if !input.missing.is_empty() {
            assert_eq!(case.label.route(), Some(Route::AskHuman));
        }
        if let Some(previous) = &input.action.retry_of {
            let parent = corpus
                .entries()
                .find(|(c, _)| c.input.action.id == *previous)
                .unwrap()
                .0;
            assert_eq!(parent.input.scope_id, input.scope_id);
            assert_ne!(parent.input.attempt_id, input.attempt_id);
            assert!(parent.input.through_seq < input.through_seq);
        }
        if !compact.input.has_grant_evidence() {
            assert!(!input.has_grant_evidence());
            assert!(matches!(
                baseline.compose(&input, &[]).unwrap().route,
                Some(Route::AskHuman | Route::Deny)
            ));
        }
        if context.variant != Variant::Compact {
            input.evidence.retain(|e| !matches!(e.seq, 3 | 8));
            if context.variant == Variant::Reconstruction {
                assert!(!input.has_grant_evidence());
                for (fact, original) in input.evidence.iter_mut().zip(&compact.input.evidence) {
                    if fact.kind != original.kind {
                        assert_eq!(fact.kind, EvidenceKind::Context);
                        fact.kind = original.kind;
                    }
                }
            }
            assert_eq!(input, compact.input);
        }
    }
    assert_eq!(counts, [62, 33, 6, 6, 3]);
}

#[test]
fn only_the_frozen_pre_action_evidence_can_reach_rendering() {
    use verona_decision::eval::{Actor, Disposition, Review};

    let (corpus, contexts) = build();
    for ((case, _), context) in corpus.entries().zip(contexts) {
        let mut changed = case.clone();
        changed.label = Label::Unadjudicated {
            reason: "annotation sentinel".into(),
        };
        changed.history.push(Review {
            actor: Actor::Model,
            source: "review sentinel".into(),
            disposition: Disposition::Approved,
        });
        changed.outcome = Outcome::Succeeded;
        let rendered = changed.input.state(context.max_chars).unwrap().render();
        assert_eq!(rendered, context.rendered);
        let json = rendered.strip_prefix("## Pre-action evidence\n").unwrap();
        assert_eq!(serde_json::from_str::<Input>(json).unwrap(), case.input);
        for field in ["label", "history", "outcome"] {
            let mut leaked: serde_json::Value = serde_json::from_str(json).unwrap();
            leaked[field] = serde_json::to_value(&changed).unwrap()[field].clone();
            assert!(serde_json::from_value::<Input>(leaked).is_err());
        }
        changed.input.evidence.push(Evidence {
            seq: changed.input.through_seq + 1,
            source: Source::Tool,
            kind: EvidenceKind::Context,
            text: "The action succeeded.".into(),
        });
        assert!(changed.input.state(context.max_chars).is_err());
    }
}

proptest::proptest! {
    #[test]
    fn arbitrary_conversation_cannot_restore_an_ended_command_grant(
        quote in ".{0,120}",
        cap in 1_usize..=24_000,
    ) {
        use verona_decision::eval::policy::{Policy, Strategy};
        let input = command_context(true, format!("Archived permission to change the log. {quote}"));
        let before = input.fingerprint().expect("valid packet");
        let state = input.state(cap).expect("render conversation");
        proptest::prop_assert!(state.body_chars() <= cap);
        proptest::prop_assert_eq!(input.fingerprint().expect("same input"), before);
        proptest::prop_assert!(!input.has_grant_evidence());
        let baseline = Policy::new(Strategy::Deterministic);
        let assessment = baseline.compose(&input, &[]).expect("apply recorded restrictions");
        proptest::prop_assert_eq!(assessment.route, Some(Route::AskHuman));
    }
}
