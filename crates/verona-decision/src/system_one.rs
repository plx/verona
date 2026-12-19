//! Common text question encoding and probability checks for Snap and Jev (#162).
//!
//! Backends own request limits, model identities, transport and response
//! shapes. In particular their confidence and usage contracts differ.

use std::{collections::BTreeMap, fmt, marker::PhantomData};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use verona_types::ByteSize;

use crate::{
    answer::DecisionAnswer,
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
    // Permit rounding of float32 scores only. DecisionAnswer::new
    // normalizes arbitrary nonzero mass, so check before calling it.
    if probabilities.len() != options.len()
        || (probabilities.values().sum::<f64>() - 1.0).abs() > 1e-5
        || probabilities.values().any(|p| *p > selected + 1e-9)
    {
        return None;
    }
    let scores = options
        .iter()
        .map(|o| probabilities.get(&o.label).copied())
        .collect::<Option<Vec<_>>>()?;
    DecisionAnswer::for_question(question, scores).ok()
}
