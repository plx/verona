//! Text request lowering and strict answer correlation for Snap 1.3 (#547).

use std::{collections::BTreeMap, fmt, marker::PhantomData};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use super::{
    DecisionQuestion, DecisionResponse, DecisionState, DecisionUsage, MODEL, SubqFailure,
    SubqObservation, SubqUsage,
};
use crate::{
    answer::DecisionAnswer,
    question::{DecisionOption, QuestionKind},
};

const INVALID: SubqFailure = SubqFailure::InvalidResponse;

#[derive(Serialize)]
struct Request<'a> {
    model: &'static str,
    state: String,
    #[serde(serialize_with = "named")]
    questions: &'a [DecisionQuestion],
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Question<'a> {
    Noul {
        instructions: &'a str,
    },
    Choice {
        instructions: &'a str,
        #[serde(serialize_with = "options")]
        criteria: &'a [DecisionOption],
    },
}

fn options<S: Serializer>(values: &[DecisionOption], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_map(values.iter().map(|o| (&o.label, &o.description)))
}

fn named<S: Serializer>(questions: &[DecisionQuestion], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_map(questions.iter().enumerate().map(|(index, question)| {
        let instructions = question.instructions();
        let value = match question.kind() {
            QuestionKind::YesNo => Question::Noul { instructions },
            QuestionKind::Choice { options } => Question::Choice {
                instructions,
                criteria: options,
            },
        };
        (format!("q{index}"), value)
    }))
}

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
    let body = serde_json::to_vec(&Request {
        model: MODEL,
        state: state.render(),
        questions,
    })
    .map_err(|_| SubqFailure::Unsupported)?;
    if body.len() > 32 * 1024 * 1024 {
        return Err(SubqFailure::Unsupported);
    }
    Ok(body)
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

// JSON objects with repeated names otherwise collapse into a plausible last value.
fn unique<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Unique<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object with unique names")
        }
        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((name, value)) = map.next_entry()? {
                if entries.insert(name, value).is_some() {
                    return Err(de::Error::custom("duplicate Snap key"));
                }
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Unique(PhantomData))
}

impl Answer {
    fn normalize(&self, question: &DecisionQuestion) -> Result<DecisionAnswer, SubqFailure> {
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
                QuestionKind::Choice { options },
            ) => {
                let selected = probabilities.get(choice).ok_or(INVALID)?;
                // Permit rounding of float32 scores only. DecisionAnswer::new
                // normalizes arbitrary nonzero mass, so check before calling it.
                if probabilities.len() != options.len()
                    || (probabilities.values().sum::<f64>() - 1.0).abs() > 1e-5
                    || probabilities.values().any(|p| *p > selected + 1e-9)
                {
                    return Err(INVALID);
                }
                let scores = options
                    .iter()
                    .map(|o| probabilities.get(&o.label).copied().ok_or(INVALID))
                    .collect::<Result<Vec<_>, _>>()?;
                DecisionAnswer::for_question(question, scores)
                    .and_then(|answer| answer.with_confidence(*confidence))
                    .map_err(|_| INVALID)
            }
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
    evidence.wire = Some(serde_json::to_value(&response).map_err(|_| INVALID)?);
    Ok(DecisionResponse {
        answers,
        usage: DecisionUsage::default(),
    })
}
