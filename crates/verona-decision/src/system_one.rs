//! Common text question encoding and probability checks for Snap and Jev (#162).
//!
//! Backends own request limits, model identities, transport and response
//! shapes. In particular their confidence and usage contracts differ.

use std::{collections::BTreeMap, fmt, marker::PhantomData};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use verona_types::ByteSize;

use crate::{
    answer::{DecisionAnswer, PROBABILITY_TOLERANCE},
    question::{DecisionOption, DecisionQuestion, DecisionState, QuestionKind},
};

// Keep the production path while binding replay to a local server (#298).
#[cfg(feature = "replay")]
pub(super) fn replay(
    endpoint: &str,
    port: u16,
) -> Result<(verona_provider::http::HttpClient, String), verona_provider::http::HttpError> {
    use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};

    let http = HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        max_error_body_bytes: 0,
        ..HttpConfig::default()
    })?;
    let path = endpoint.splitn(4, '/').nth(3).unwrap_or_default();
    Ok((http, format!("http://127.0.0.1:{port}/{path}")))
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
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

pub(super) const MAX_REQUEST_BYTES: ByteSize = ByteSize::from_mib(32);

pub(super) fn request(
    model: &str,
    state: &DecisionState,
    questions: &[DecisionQuestion],
) -> Option<Vec<u8>> {
    let body = serde_json::to_vec(&Request {
        model,
        state: state.render(),
        questions,
    })
    .ok()?;
    (ByteSize::from_len(body.len()) <= MAX_REQUEST_BYTES).then_some(body)
}

// JSON objects with repeated names otherwise collapse into a plausible last value.
pub(super) fn unique<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Unique<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object with unique names")
        }
        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((name, value)) = map.next_entry()? {
                if entries.insert(name, value).is_some() {
                    return Err(de::Error::custom("duplicate object key"));
                }
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Unique(PhantomData))
}

pub(super) fn choice(
    question: &DecisionQuestion,
    winner: &str,
    probabilities: &BTreeMap<String, f64>,
) -> Option<DecisionAnswer> {
    let QuestionKind::Choice { options } = question.kind() else {
        return None;
    };
    let selected = probabilities.get(winner)?;
    // Sum raw float32 scores in label order before normalizing in question
    // order. Compare the reported winner at the rounded upper bound.
    if probabilities.len() != options.len()
        || (probabilities.values().sum::<f64>() - 1.0).abs() > 1e-5
        || probabilities
            .values()
            .any(|p| *p > selected + PROBABILITY_TOLERANCE)
    {
        return None;
    }
    let scores = options
        .iter()
        .map(|o| probabilities.get(&o.label).copied())
        .collect::<Option<Vec<_>>>()?;
    DecisionAnswer::for_question(question, scores).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_scores_keep_their_rounding_and_label_order() {
        let options = |labels: &[&str]| {
            DecisionQuestion::choice(
                "Which?",
                labels
                    .iter()
                    .map(|label| DecisionOption::new(*label, "Option.")),
            )
            .unwrap()
        };
        let question = options(&["b", "a"]);
        for (total, accepted) in [
            (0.999_99_f64.next_down(), false),
            (0.999_99, true),
            (1.000_01_f64.next_down(), true),
            (1.000_01, false),
        ] {
            let scores = BTreeMap::from([("a".into(), total / 2.0), ("b".into(), total / 2.0)]);
            let answer = choice(&question, "a", &scores);
            assert_eq!(answer.is_some(), accepted, "{total}");
            if let Some(answer) = answer {
                assert_eq!(answer.top(), "b");
                assert_eq!(answer.probability("b"), Some(0.5));
            }
        }
        // Summing in question order would exceed the raw tolerance.
        let scores = BTreeMap::from([
            ("a".into(), 0.57),
            ("b".into(), 0.06),
            ("c".into(), 0.370_01),
        ]);
        assert!(choice(&options(&["c", "b", "a"]), "a", &scores).is_some());

        // Raw winner comparison permits equality at the rounded upper bound.
        let question = options(&["a", "b"]);
        let upper = 0.500_000_000_5_f64;
        for (other, accepted) in [(upper, true), (upper.next_up(), false)] {
            let scores = BTreeMap::from([("a".into(), 0.499_999_999_5), ("b".into(), other)]);
            let answer = choice(&question, "a", &scores);
            assert_eq!(answer.is_some(), accepted);
            if let Some(answer) = answer {
                assert_eq!(answer.top(), "b");
                assert!(!answer.has_top_tie());
            }
        }
    }
}
