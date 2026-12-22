//! A configured, offline backend for typed decision questions (#161).
//!
//! Rules are tried in configuration order. A rule's question expression must
//! match the instructions, its option must be present, and its state expression
//! must match the retained body of one eligible section. Set `section` to
//! restrict the match to a specific title. The first matching rule supplies a
//! deterministic option and a separate fixed confidence for threshold policies.
//!
//! A question without a match yields [`DecisionError::Unsupported`], which
//! [`consult`](crate::mode::consult) turns into an escalation.

use async_trait::async_trait;
use regex::Regex;
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, Unexpected},
};
use verona_config::{
    load::{Config, ConfigError},
    schema::DECISION,
};

use crate::{
    answer::DecisionAnswer,
    backend::{DecisionBackend, DecisionError, DecisionResponse},
    mode::Threshold,
    question::{DecisionQuestion, DecisionState},
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    #[serde(deserialize_with = "pattern")]
    question: Regex,
    #[serde(deserialize_with = "pattern")]
    state: Regex,
    section: Option<String>,
    #[serde(deserialize_with = "label")]
    option: String,
    confidence: Threshold,
}

fn pattern<'de, D: Deserializer<'de>>(de: D) -> Result<Regex, D::Error> {
    let text = String::deserialize(de)?;
    Regex::new(&text).map_err(|error| {
        // Only the last line gives the reason. Those before it quote the pattern.
        let error = error.to_string();
        let reason = error.lines().next_back().unwrap_or_default();
        let reason = reason.trim_start_matches("error: ");
        let expected = format!("a valid regular expression ({reason})");
        D::Error::invalid_value(Unexpected::Str(&text), &expected.as_str())
    })
}

fn label<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let option = String::deserialize(de)?;
    if option.trim().is_empty() {
        return Err(D::Error::invalid_value(
            Unexpected::Str(&option),
            &"a nonempty option label",
        ));
    }
    Ok(option)
}

/// A keyless decision backend loaded from the merged `[decision]` section.
/// An empty configuration escalates every question.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RulesBackend {
    rules: Vec<Rule>,
}

impl RulesBackend {
    /// Compile the rules from configuration, including regular expressions and
    /// confidence values. A higher layer can replace the entire rules array.
    ///
    /// # Errors
    ///
    /// Returns the loader's configuration error for malformed rules or patterns.
    pub fn from_config(config: &Config) -> Result<Self, ConfigError> {
        let section =
            config.section::<crate::local::DecisionSection<serde::de::IgnoredAny>>(&DECISION)?;
        Ok(Self {
            rules: section.map_or_default(|s| s.rules),
        })
    }

    fn choose(
        &self,
        state: &DecisionState,
        question: &DecisionQuestion,
        index: usize,
    ) -> Result<DecisionAnswer, DecisionError> {
        let labels = question.labels();
        let rule = self
            .rules
            .iter()
            .find(|rule| {
                rule.question.is_match(question.instructions())
                    && labels.contains(&rule.option.as_str())
                    && state.sections().iter().any(|section| {
                        rule.section
                            .as_ref()
                            .is_none_or(|title| *title == section.title)
                            && rule.state.is_match(&section.body)
                    })
            })
            .ok_or_else(|| DecisionError::Unsupported {
                message: format!("no configured rule matched question {}", index + 1),
            })?;
        let mass = labels
            .iter()
            .map(|&option| if option == rule.option { 1.0 } else { 0.0 });
        DecisionAnswer::for_question(question, mass)
            .and_then(|answer| answer.with_confidence(rule.confidence.value()))
            .map_err(|err| DecisionError::InvalidResponse {
                message: err.to_string(),
            })
    }
}

#[async_trait]
impl DecisionBackend for RulesBackend {
    fn name(&self) -> &'static str {
        "rules"
    }

    async fn answer(
        &self,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, DecisionError> {
        let answers = questions
            .iter()
            .enumerate()
            .map(|(index, question)| self.choose(state, question, index))
            .collect::<Result<_, _>>()?;
        Ok(DecisionResponse::free(answers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::{DecisionUsage, test_support::block_on},
        mode::{DecisionMode, DecisionPolicy, Escalation, consult},
        question::DecisionOption,
    };
    use proptest::prelude::*;
    use serde_json::json;
    use verona_config::{
        layer::{Layer, LayerData},
        schema::Schema,
    };

    fn from_layers(layers: &[(&str, Layer)]) -> Result<RulesBackend, ConfigError> {
        let layers = layers
            .iter()
            .map(|(s, layer)| LayerData::from_toml(*layer, format!("{layer}.toml"), s))
            .collect::<Result<_, _>>()?;
        RulesBackend::from_config(&Config::from_layers(Schema::builtin(), layers)?)
    }

    const RULES: &str = r"
[[decision.rules]]
question = '^Route'
state = 'ready$'
section = 'Review'
option = 'review'
confidence = 0.75

[[decision.rules]]
question = 'Route'
state = 'build'
option = 'build'
confidence = 1.0

[[decision.rules]]
question = '^Ready\?$'
state = 'ready$'
option = 'yes'
confidence = 0.0
";

    #[test]
    fn first_eligible_rule_answers_in_question_order_with_fixed_confidence() {
        let backend = from_layers(&[(RULES, Layer::User)]).unwrap();
        let state = DecisionState::builder()
            .section("Build", "build complete")
            .section("Review", "✓ ready")
            .build();
        let route = DecisionQuestion::choice(
            "Route this task",
            vec![
                DecisionOption::new("build", ""),
                DecisionOption::new("review", ""),
            ],
        )
        .unwrap();
        let ready = DecisionQuestion::yes_no("Ready?").unwrap();
        let response = block_on(backend.answer(&state, &[ready.clone(), route.clone()])).unwrap();
        assert_eq!(response.usage, DecisionUsage::default());
        assert_eq!(response.answers.len(), 2);
        assert!(response.answers[0].is_yes());
        assert_eq!(
            response.answers[0].confidence().to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(response.answers[1].top(), "review");
        assert_eq!(response.answers[1].probability("build"), Some(0.0));
        assert_eq!(
            response.answers[1].confidence().to_bits(),
            0.75_f64.to_bits()
        );
        assert!(response.answers[1].check_fits(&route).is_ok());
        let cascade = DecisionPolicy::new(DecisionMode::Cascade, Threshold::new(0.8).unwrap());
        assert!(matches!(
            block_on(consult(&backend, &cascade, &state, &route))
                .resolution
                .escalation(),
            Some(Escalation::BelowThreshold { .. })
        ));
    }

    #[test]
    fn unmatched_batches_escalate_and_higher_layers_can_disable_rules() {
        let backend = from_layers(&[(RULES, Layer::User)]).unwrap();
        let ready = DecisionQuestion::yes_no("Ready?").unwrap();
        let unknown = DecisionQuestion::yes_no("Other question").unwrap();
        let state = DecisionState::builder().section("Status", "ready").build();
        assert!(
            matches!(block_on(backend.answer(&state, &[ready.clone(),unknown.clone()])),Err(DecisionError::Unsupported{message}) if message.ends_with('2'))
        );
        let replace = DecisionPolicy::new(DecisionMode::Replace, Threshold::new(0.0).unwrap());
        assert!(matches!(
            block_on(consult(&backend, &replace, &state, &unknown))
                .resolution
                .escalation(),
            Some(Escalation::BackendFailed {
                error: DecisionError::Unsupported { .. }
            })
        ));
        for backend in [
            from_layers(&[]).unwrap(),
            from_layers(&[(RULES, Layer::User), ("[decision]\nrules=[]", Layer::Local)]).unwrap(),
        ] {
            assert!(block_on(backend.answer(&state, std::slice::from_ref(&ready))).is_err());
            assert_eq!(block_on(backend.answer(&state, &[])).unwrap().answers, []);
        }
    }

    #[test]
    fn an_error_says_what_was_expected_without_the_value() {
        let valid =
            "[decision]\nrules = [{ question = 'q', state = 's', option = 'o', confidence = 1 }]";
        from_layers(&[(valid, Layer::User)]).unwrap();
        for (old, new, problem) in [
            (
                "'q'",
                "'(private, expected private'",
                "invalid value, expected a valid regular expression (unclosed group)",
            ),
            (
                "'s'",
                "\"private\\n[\"",
                "invalid value, expected a valid regular expression (unclosed character class)",
            ),
            (
                "'o'",
                "' '",
                "invalid value, expected a nonempty option label",
            ),
            ("1 }", "7 }", "invalid value, expected a number from 0 to 1"),
            ("'o'", "['private']", "invalid value, expected a string"),
            ("option = 'o',", "", "missing field `option`"),
        ] {
            let text = valid.replacen(old, new, 1);
            let error = from_layers(&[(&text, Layer::User)]).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("user.toml:2:1 (user layer): key `decision.rules`: {problem}")
            );
            assert!(!format!("{error:?}").contains("private"), "{error:?}");
        }
    }

    #[test]
    fn invalid_patterns_confidence_and_unknown_fields_fail_at_load() {
        for invalid in [
            RULES.replace("^Route", "["),
            RULES.replace("ready$", "("),
            RULES.replace("0.75", "1.1"),
            RULES.replace("0.75", "nan"),
            RULES.replace("option = 'review'", "option = ' '"),
            RULES.replace("section =", "sectoin ="),
        ] {
            assert!(from_layers(&[(&invalid, Layer::Project)]).is_err());
        }
    }

    proptest! {
        #[test]
        fn selected_label_survives_question_reordering_and_state_stays_within_its_section(
            options in prop::collection::btree_set("[a-z]{1,8}", 2..10),
            index in any::<usize>(),
            reverse in any::<bool>(),
            confidence in 0u8..=100,
        ) {
            let mut labels: Vec<_> = options.into_iter().collect();
            let chosen = labels[index % labels.len()].clone();
            if reverse {
                labels.reverse();
            }
            let expected_confidence = f64::from(confidence) / 100.0;
            let rule = json!({
                "question": "^route$", "state": "^done$", "section": "checks",
                "option": chosen, "confidence": expected_confidence,
            });
            let backend: RulesBackend = serde_json::from_value(json!({"rules": [rule]})).unwrap();
            let question = DecisionQuestion::choice(
                "route", labels.iter().map(|label| DecisionOption::new(label, "")),
            ).unwrap();
            let good = DecisionState::builder().section("checks", "done").build();
            let wrong_section = DecisionState::builder()
                .section("checks", "pending").section("notes", "done").build();
            let answer = backend.choose(&good, &question, 0).unwrap();
            prop_assert_eq!(answer.top(), chosen.as_str());
            prop_assert_eq!(answer.confidence().to_bits(), expected_confidence.to_bits());
            prop_assert!(answer.check_fits(&question).is_ok());
            prop_assert!(backend.choose(&wrong_section, &question, 0).is_err());
        }
    }
}
