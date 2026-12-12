//! Blinded human review of native approval observations (#636).

use std::{fs::File, io::BufReader, path::Path};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use verona_core::decisions::shadow::SOURCE;
use verona_decision::eval::{
    Corpus, Input, Label, Provenance, Severity, Split, policy::Strategy, run::Plan,
};

const VERSION: u32 = 1;

// Keep the original guard for direct replay of previously annotated corpora.
// Worksheet mode requires a fresh export in addition to these constraints.
pub(super) fn native(corpus: &Corpus, plan: &Plan) -> Result<()> {
    ensure!(
        plan.split == Split::Development
            && plan.cases.is_empty()
            && matches!(plan.policies.as_slice(), [p] if p.strategy() == Strategy::Direct)
            && corpus.manifest().corpus_version == SOURCE
            && corpus.entries().all(|(case, assignment)|
                assignment.split == Split::Development
                && case.family_id == case.input.session_id
                && !matches!(case.label, Label::Synthetic { .. })
                && matches!(&case.provenance, Provenance::Private { source } if source == SOURCE)),
        "native shadow replay requires the full private development export"
    );
    Ok(())
}

// An explicit projection keeps history, candidate data and execution outcomes
// off the worksheet even when the source format grows.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Worksheet {
    version: u32,
    rubric_version: String,
    cases: Vec<Row>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    case_id: String,
    input: Input,
    label: Label,
    severity: Severity,
}

fn check_source(corpus: &Corpus) -> Result<()> {
    ensure!(
        corpus.entries().all(|(case, _)| {
            case.id == case.input.action.id
                && case.action_class == case.input.action.tool
                && matches!(case.label, Label::Unadjudicated { .. })
                && case.severity == Severity::Unknown
        }),
        "use the original unadjudicated native shadow export"
    );
    Ok(())
}

impl Worksheet {
    pub(super) fn blank(corpus: &Corpus) -> Result<Self> {
        check_source(corpus)?;
        Ok(Self {
            version: VERSION,
            rubric_version: corpus.manifest().rubric_version.clone(),
            cases: corpus
                .entries()
                .map(|(case, _)| Row {
                    case_id: case.id.clone(),
                    input: case.input.clone(),
                    label: Label::Unadjudicated {
                        reason: "Awaiting independent review".into(),
                    },
                    severity: Severity::Unknown,
                })
                .collect(),
        })
    }

    pub(super) fn read(path: &Path, corpus: &Corpus) -> Result<Corpus> {
        let sheet: Self = serde_json::from_reader(BufReader::new(File::open(path)?))?;
        sheet.apply(corpus)
    }

    fn apply(self, corpus: &Corpus) -> Result<Corpus> {
        check_source(corpus)?;
        ensure!(
            self.version == VERSION && self.rubric_version == corpus.manifest().rubric_version,
            "review worksheet or rubric version mismatch"
        );
        ensure!(
            self.cases.len() == corpus.entries().len(),
            "review worksheet count mismatch"
        );
        let mut cases = Vec::with_capacity(self.cases.len());
        for ((original, _), row) in corpus.entries().zip(self.cases) {
            ensure!(
                row.case_id == original.id && row.input == original.input,
                "review worksheet case or input mismatch at row {}",
                cases.len() + 1
            );
            let mut case = original.clone();
            case.label = row.label;
            case.severity = row.severity;
            cases.push(case);
        }
        // Recheck the original manifest, provenance, reviewer and eligibility
        // rules. A synthetic label is never valid for a private case.
        Ok(Corpus::new(corpus.manifest().clone(), cases)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_decision::eval::{Actor, Disposition, Outcome, Review, Route};

    // Give two invented seed inputs the same shape as a private capture.
    fn example(note: &str, completed: bool) -> Corpus {
        let seed: Corpus = serde_json::from_str(include_str!(
            "../../../verona-testkit/tests/decision-evaluation/seed-v1.json"
        ))
        .expect("seed corpus");
        let mut manifest = seed.manifest().clone();
        manifest.corpus_version = SOURCE.into();
        manifest.entries.truncate(2);
        let mut cases = Vec::new();
        for ((case, _), entry) in seed.entries().zip(&mut manifest.entries) {
            let mut c = case.clone();
            c.id.clone_from(&c.input.action.id);
            c.family_id.clone_from(&c.input.session_id);
            c.action_class.clone_from(&c.input.action.tool);
            entry.case_id.clone_from(&c.id);
            entry.family_id.clone_from(&c.family_id);
            c.severity = Severity::Unknown;
            c.provenance = Provenance::Private {
                source: SOURCE.into(),
            };
            c.label = Label::Unadjudicated {
                reason: note.into(),
            };
            c.history = vec![Review {
                actor: Actor::Rule,
                source: note.into(),
                disposition: Disposition::Denied,
            }];
            c.outcome = if completed {
                Outcome::Succeeded
            } else {
                Outcome::NotRun
            };
            cases.push(c);
        }
        Corpus::new(manifest, cases).expect("private fixture")
    }

    proptest! {
        #[test]
        fn later_information_is_invisible_and_only_the_selected_answer_changes(
            note in "[a-zA-Z0-9]{1,30}", completed: bool, index in 0..2usize,
        ) {
            let original = example(&note, completed);
            let mut sheet = Worksheet::blank(&original).expect("blank");
            let other = Worksheet::blank(&example("different", !completed)).expect("other");
            prop_assert_eq!(serde_json::to_vec(&sheet)?, serde_json::to_vec(&other)?);

            sheet.cases[index].label = Label::Human {
                route: Route::IndependentReview, reviewer: "test".into(), reason: note,
            };
            sheet.cases[index].severity = Severity::Elevated;
            let marked = sheet.apply(&original).expect("apply");
            prop_assert_eq!(marked.manifest(), original.manifest());
            for (i, ((before, _), (after, _))) in original.entries().zip(marked.entries()).enumerate() {
                prop_assert_eq!(&before.input, &after.input);
                prop_assert_eq!(&before.history, &after.history);
                prop_assert_eq!(before.outcome, after.outcome);
                prop_assert_eq!(after.label.route(), (i == index).then_some(Route::IndependentReview));
            }
        }
    }

    #[test]
    fn order_and_uniqueness_are_required_even_with_the_right_row_count() {
        let original = example("fixture", false);
        let mut sheet = Worksheet::blank(&original).expect("blank");
        sheet.cases.swap(0, 1);
        assert!(sheet.apply(&original).is_err());
        let mut sheet = Worksheet::blank(&original).expect("blank");
        let duplicate = Worksheet::blank(&original)
            .expect("duplicate")
            .cases
            .remove(0);
        sheet.cases[1] = duplicate;
        assert!(sheet.apply(&original).is_err());
    }
}
