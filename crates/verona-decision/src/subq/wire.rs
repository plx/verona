//! Text request lowering and strict answer correlation for Snap 1.3 (#547).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    DecisionQuestion, DecisionResponse, DecisionState, DecisionUsage, MODEL, SubqFailure,
    SubqObservation, SubqUsage,
};
use crate::{
    answer::DecisionAnswer,
    question::QuestionKind,
    system_one::{self, unique},
};

const INVALID: SubqFailure = SubqFailure::InvalidResponse;

pub(super) fn request(
    state: &DecisionState,
    questions: &[DecisionQuestion],
) -> Result<Vec<u8>, SubqFailure> {
    if !(1..=256).contains(&questions.len())
        || questions
            .iter()
            .any(|q| matches!(q.kind(), QuestionKind::Choice { options } if options.len() > 2500))
    {
        return Err(SubqFailure::Unsupported);
    }
    system_one::request(MODEL, state, questions).ok_or(SubqFailure::Unsupported)
}

#[derive(Deserialize, Serialize)]
struct Response {
    model: String,
    #[serde(deserialize_with = "unique")]
    answers: BTreeMap<String, Answer>,
    usage: SubqUsage,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Answer {
    Noul {
        noul: f64,
    },
    Choice {
        choice: String,
        #[serde(deserialize_with = "unique")]
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
}

impl Answer {
    fn normalize(&self, question: &DecisionQuestion) -> Result<DecisionAnswer, SubqFailure> {
        #[expect(
            clippy::map_err_ignore,
            reason = "an attempt records only a SubqFailure, which has no text of the provider, and the answer's error can quote an option or a number"
        )]
        match (self, question.kind()) {
            (Self::Noul { noul }, QuestionKind::YesNo) => {
                DecisionAnswer::yes_no(*noul).map_err(|_| INVALID)
            }
            (
                Self::Choice {
                    choice,
                    probabilities,
                    confidence,
                },
                QuestionKind::Choice { .. },
            ) => system_one::choice(question, choice, probabilities)
                .ok_or(INVALID)?
                .with_confidence(*confidence)
                .map_err(|_| INVALID),
            _ => Err(INVALID),
        }
    }
}

pub(super) fn decode(
    bytes: &[u8],
    questions: &[DecisionQuestion],
    evidence: &mut SubqObservation,
    secret: &str,
) -> Result<DecisionResponse, SubqFailure> {
    #[expect(
        clippy::map_err_ignore,
        reason = "an attempt records only a SubqFailure, which has no text of the provider, and serde's error can quote the answer"
    )]
    let response: Response = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    evidence.usage = Some(response.usage);
    if response.model != MODEL {
        if !response.model.contains(secret)
            && response.model.starts_with("subq-")
            && response.model.len() <= 100
            && response
                .model
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            evidence.returned_model = Some(response.model);
        }
        return Err(SubqFailure::ModelMismatch);
    }
    evidence.returned_model = Some(response.model.clone());
    if response.answers.len() != questions.len() {
        return Err(INVALID);
    }
    let answers = questions
        .iter()
        .enumerate()
        .map(|(i, question)| {
            response
                .answers
                .get(&format!("q{i}"))
                .ok_or(INVALID)?
                .normalize(question)
        })
        .collect::<Result<_, _>>()?;
    #[expect(
        clippy::map_err_ignore,
        reason = "an attempt records only a SubqFailure, and an answer that was read from JSON can be written as JSON"
    )]
    let wire = serde_json::to_value(&response).map_err(|_| INVALID)?;
    evidence.wire = Some(wire);
    Ok(DecisionResponse {
        answers,
        usage: DecisionUsage::default(),
    })
}
