//! Decision answers: a probability per option, the top option, and its
//! confidence.
//!
//! Owned by #57: Decision model types and backend trait.

use serde::{Deserialize, Serialize};

use crate::question::{DecisionQuestion, NO, YES};

/// Allowed gap from the maximum and allowed deviation of a normalized
/// total from one.
pub(super) const PROBABILITY_TOLERANCE: f64 = 1e-9;

/// A decision model's answer to one [`DecisionQuestion`].
///
/// Probabilities are listed per option in the question's order and sum to
/// one. The top option is the most probable one, the first in order on a
/// tie (probabilities within `1e-9` of the maximum count as tied). Its
/// confidence defaults to its probability. A backend that reports a
/// calibrated confidence of its own can set it with
/// [`with_confidence`](Self::with_confidence).
///
/// Construction and deserialization both validate, so every value of this
/// type is well formed. Whether it fits a particular question is checked by
/// [`check_fits`](Self::check_fits).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawAnswer")]
pub struct DecisionAnswer {
    probabilities: Vec<OptionProbability>,
    top: String,
    confidence: f64,
}

/// The probability a decision model gave one option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionProbability {
    /// The option's label.
    pub option: String,
    /// The probability, from zero to one.
    pub probability: f64,
}

impl OptionProbability {
    /// Pairs an option label with a probability.
    #[must_use]
    pub fn new(option: impl Into<String>, probability: f64) -> Self {
        Self {
            option: option.into(),
            probability,
        }
    }
}

/// Why a [`DecisionAnswer`] could not be built, or does not fit a question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnswerError {
    /// The answer named no options.
    #[error("a decision answer needs at least one option")]
    NoOptions,
    /// An option label was empty or repeated.
    #[error("option label {label:?} is empty or repeated")]
    BadLabel {
        /// The offending label.
        label: String,
    },
    /// A probability was negative, above one, or not a number.
    #[error("probability {value} for option {option:?} is not between 0 and 1")]
    BadProbability {
        /// The option it was given for.
        option: String,
        /// The value given.
        value: f64,
    },
    /// Every probability was zero, so there is nothing to normalize.
    #[error("the probabilities sum to zero")]
    ZeroMass,
    /// Probabilities supplied as normalized did not sum to one.
    #[error("the probabilities sum to {sum}, not 1")]
    NotNormalized {
        /// The sum found.
        sum: f64,
    },
    /// The top option was not the first most probable option.
    #[error("top option {top:?} is not the first most probable option")]
    BadTop {
        /// The top option given.
        top: String,
    },
    /// The confidence was outside zero to one.
    #[error("confidence {value} is not between 0 and 1")]
    BadConfidence {
        /// The value given.
        value: f64,
    },
    /// The number of probabilities differs from the question's options.
    #[error("the question has {expected} options but {got} probabilities were given")]
    WrongCount {
        /// How many options the question has.
        expected: usize,
        /// How many probabilities were given.
        got: usize,
    },
    /// The answer's options differ from the question's.
    #[error("the answer's options {answer:?} do not match the question's {question:?}")]
    OptionMismatch {
        /// The question's labels, in order.
        question: Vec<String>,
        /// The answer's labels, in order.
        answer: Vec<String>,
    },
}

impl DecisionAnswer {
    /// Builds an answer from a probability per option, normalizing the
    /// probabilities to sum to one. The top option is the most probable,
    /// the first in order on a tie, and its confidence is its normalized
    /// probability.
    ///
    /// # Errors
    ///
    /// Returns an error if there are no options, a label is empty or
    /// repeated, a probability is outside zero to one, or every probability
    /// is zero.
    pub fn new(
        probabilities: impl IntoIterator<Item = OptionProbability>,
    ) -> Result<Self, AnswerError> {
        let mut probabilities: Vec<_> = probabilities.into_iter().collect();
        check_options(&probabilities)?;
        let sum: f64 = probabilities.iter().map(|p| p.probability).sum();
        if sum <= 0.0 {
            return Err(AnswerError::ZeroMass);
        }
        for p in &mut probabilities {
            p.probability /= sum;
        }
        let top = leaders(&probabilities)
            .next()
            .ok_or(AnswerError::NoOptions)?;
        Ok(Self {
            top: top.option.clone(),
            confidence: top.probability,
            probabilities,
        })
    }

    /// Builds an answer for `question` from probabilities given in the
    /// question's option order.
    ///
    /// # Errors
    ///
    /// Returns [`AnswerError::WrongCount`] if the count differs from the
    /// question's options, or any error [`new`](Self::new) returns.
    pub fn for_question(
        question: &DecisionQuestion,
        probabilities: impl IntoIterator<Item = f64>,
    ) -> Result<Self, AnswerError> {
        let labels = question.labels();
        let probabilities: Vec<f64> = probabilities.into_iter().collect();
        if probabilities.len() != labels.len() {
            return Err(AnswerError::WrongCount {
                expected: labels.len(),
                got: probabilities.len(),
            });
        }
        Self::new(
            labels
                .into_iter()
                .zip(probabilities)
                .map(|(label, p)| OptionProbability::new(label, p)),
        )
    }

    /// Checks a distribution supplied in question order. The total must
    /// already be within `1e-9` of one. As with [`Self::for_question`], the
    /// resulting answer divides the scores by their actual total.
    ///
    /// # Errors
    ///
    /// Returns [`AnswerError::NotNormalized`] for a bad total, or an error
    /// from [`Self::for_question`] for invalid scores or a wrong count.
    pub fn from_normalized_probabilities(
        question: &DecisionQuestion,
        probabilities: &[f64],
    ) -> Result<Self, AnswerError> {
        check_total(probabilities.iter().copied())?;
        Self::for_question(question, probabilities.iter().copied())
    }

    /// Builds an answer to a yes/no question from the probability of yes.
    ///
    /// # Errors
    ///
    /// Returns an error if `p_yes` is outside zero to one.
    pub fn yes_no(p_yes: f64) -> Result<Self, AnswerError> {
        if !(0.0..=1.0).contains(&p_yes) {
            return Err(AnswerError::BadProbability {
                option: YES.to_owned(),
                value: p_yes,
            });
        }
        Self::new([
            OptionProbability::new(YES, p_yes),
            OptionProbability::new(NO, 1.0 - p_yes),
        ])
    }

    /// Replaces the confidence with one the backend reported, for backends
    /// whose confidence is calibrated separately from the top probability.
    ///
    /// # Errors
    ///
    /// Returns an error if `confidence` is outside zero to one.
    pub fn with_confidence(mut self, confidence: f64) -> Result<Self, AnswerError> {
        if !(0.0..=1.0).contains(&confidence) {
            return Err(AnswerError::BadConfidence { value: confidence });
        }
        self.confidence = confidence;
        Ok(self)
    }

    /// The probability per option, in the question's order.
    #[must_use]
    pub fn probabilities(&self) -> &[OptionProbability] {
        &self.probabilities
    }

    /// The probability given `option`, if the answer names it.
    #[must_use]
    pub fn probability(&self, option: &str) -> Option<f64> {
        self.probabilities
            .iter()
            .find(|p| p.option == option)
            .map(|p| p.probability)
    }

    /// The label of the top option.
    #[must_use]
    pub fn top(&self) -> &str {
        &self.top
    }

    /// The selected option's probability. In a near tie this can be
    /// slightly below the maximum, independently of [`Self::confidence`].
    ///
    /// # Panics
    ///
    /// Only if the answer's private top label ceases to name an option.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "construction selects a listed option and deserialization checks the same invariant"
    )]
    pub fn top_probability(&self) -> f64 {
        self.probability(self.top())
            .expect("a validated answer names one of its options")
    }

    /// Whether more than one option is within tolerance of the maximum.
    #[must_use]
    pub fn has_top_tie(&self) -> bool {
        leaders(&self.probabilities).nth(1).is_some()
    }

    /// The confidence in the top option, from zero to one.
    #[must_use]
    pub fn confidence(&self) -> f64 {
        self.confidence
    }

    /// Whether the top option is [`YES`]. Meaningful for answers to yes/no
    /// questions.
    #[must_use]
    pub fn is_yes(&self) -> bool {
        self.top == YES
    }

    /// Checks that this answer lists exactly the question's options, in the
    /// question's order.
    ///
    /// # Errors
    ///
    /// Returns [`AnswerError::OptionMismatch`] if the options differ.
    pub fn check_fits(&self, question: &DecisionQuestion) -> Result<(), AnswerError> {
        let labels = question.labels();
        if labels
            .iter()
            .copied()
            .eq(self.probabilities.iter().map(|p| p.option.as_str()))
        {
            Ok(())
        } else {
            Err(AnswerError::OptionMismatch {
                question: labels.iter().map(ToString::to_string).collect(),
                answer: self
                    .probabilities
                    .iter()
                    .map(|p| p.option.clone())
                    .collect(),
            })
        }
    }
}

/// Checks labels and probability ranges.
fn check_options(probabilities: &[OptionProbability]) -> Result<(), AnswerError> {
    if probabilities.is_empty() {
        return Err(AnswerError::NoOptions);
    }
    for (index, p) in probabilities.iter().enumerate() {
        if p.option.trim().is_empty() || probabilities[..index].iter().any(|q| q.option == p.option)
        {
            return Err(AnswerError::BadLabel {
                label: p.option.clone(),
            });
        }
        if !(0.0..=1.0).contains(&p.probability) {
            return Err(AnswerError::BadProbability {
                option: p.option.clone(),
                value: p.probability,
            });
        }
    }
    Ok(())
}

fn check_total(scores: impl Iterator<Item = f64>) -> Result<(), AnswerError> {
    let sum: f64 = scores.sum();
    if (sum - 1.0).abs() > PROBABILITY_TOLERANCE {
        return Err(AnswerError::NotNormalized { sum });
    }
    Ok(())
}

/// Compare each option with the maximum in question order. A chain of
/// pairwise near ties can extend beyond the tolerance of the maximum.
fn leaders(probabilities: &[OptionProbability]) -> impl Iterator<Item = &OptionProbability> {
    let max = probabilities
        .iter()
        .map(|p| p.probability)
        .fold(f64::NEG_INFINITY, f64::max);
    probabilities
        .iter()
        .filter(move |p| max - p.probability <= PROBABILITY_TOLERANCE)
}

#[derive(Deserialize)]
struct RawAnswer {
    probabilities: Vec<OptionProbability>,
    top: String,
    confidence: f64,
}

impl TryFrom<RawAnswer> for DecisionAnswer {
    type Error = AnswerError;

    fn try_from(raw: RawAnswer) -> Result<Self, Self::Error> {
        check_options(&raw.probabilities)?;
        // Keep the stored scores bit-for-bit, even within rounding tolerance.
        check_total(raw.probabilities.iter().map(|p| p.probability))?;
        let top = leaders(&raw.probabilities)
            .next()
            .map(|p| p.option.as_str());
        if top != Some(raw.top.as_str()) {
            return Err(AnswerError::BadTop { top: raw.top });
        }
        if !(0.0..=1.0).contains(&raw.confidence) {
            return Err(AnswerError::BadConfidence {
                value: raw.confidence,
            });
        }
        Ok(Self {
            probabilities: raw.probabilities,
            top: raw.top,
            confidence: raw.confidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::question::DecisionOption;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    fn tools() -> DecisionQuestion {
        DecisionQuestion::choice(
            "Which tool next?",
            [
                DecisionOption::new("read", "Read a file."),
                DecisionOption::new("edit", "Edit a file."),
                DecisionOption::new("test", "Run the tests."),
            ],
        )
        .unwrap()
    }

    #[test]
    fn top_option_is_the_most_probable() {
        let answer = DecisionAnswer::for_question(&tools(), [0.2, 0.7, 0.1]).unwrap();
        assert_eq!(answer.top(), "edit");
        assert!(close(answer.confidence(), 0.7));
        assert!(close(answer.probability("read").unwrap(), 0.2));
        assert_eq!(answer.probability("missing"), None);
        answer.check_fits(&tools()).unwrap();
    }

    #[test]
    fn ties_go_to_the_first_option() {
        let answer = DecisionAnswer::for_question(&tools(), [0.4, 0.4, 0.2]).unwrap();
        assert_eq!(answer.top(), "read");
    }

    #[test]
    fn ordered_near_ties_survive_storage_and_separate_confidence() {
        let outside = 0.500_000_000_5_f64;
        let inside = outside.next_down();
        let third = 1.0 / 3.0;
        for (scores, expected, tied) in [
            ([0.5, 0.5, 0.0], "read", true),
            ([inside, 1.0 - inside, 0.0], "read", true),
            ([1.0 - inside, inside, 0.0], "read", true),
            ([outside, 1.0 - outside, 0.0], "read", false),
            ([1.0 - outside, outside, 0.0], "edit", false),
            // Only the second and third are within tolerance of the maximum.
            ([third - 7e-10, third, third + 7e-10], "edit", true),
        ] {
            let answer = DecisionAnswer::for_question(&tools(), scores)
                .unwrap()
                .with_confidence(0.91)
                .unwrap();
            assert_eq!(answer.top(), expected, "{scores:?}");
            assert_eq!(answer.has_top_tie(), tied, "{scores:?}");
            assert_eq!(Some(answer.top_probability()), answer.probability(expected));
            assert_eq!(answer.confidence().to_bits(), 0.91_f64.to_bits());
            let frozen = serde_json::to_vec(&answer).unwrap();
            let reopened: DecisionAnswer = serde_json::from_slice(&frozen).unwrap();
            assert_eq!(reopened, answer);
        }
    }

    #[test]
    fn stored_answers_check_unit_mass_without_rescaling_it() {
        let question = DecisionQuestion::yes_no("Done?").unwrap();
        for (total, accepted) in [
            (0.999_999_999_f64.next_down(), false),
            (0.999_999_999, true),
            (1.000_000_001_f64.next_down(), true),
            (1.000_000_001, false),
        ] {
            let half = total / 2.0;
            let normalized =
                DecisionAnswer::from_normalized_probabilities(&question, &[half, half]);
            assert_eq!(normalized.is_ok(), accepted, "{total}");
            if let Ok(answer) = normalized {
                assert_eq!(answer.probability("yes"), Some(0.5));
            }
            let raw = serde_json::json!({
                "probabilities":[{"option":"yes","probability":half},{"option":"no","probability":half}],
                "top":"yes","confidence":0.8,
            });
            let stored = serde_json::from_value::<DecisionAnswer>(raw.clone());
            assert_eq!(stored.is_ok(), accepted, "{total}");
            if let Ok(stored) = stored {
                assert_eq!(serde_json::to_value(stored).unwrap(), raw);
            }
        }
    }

    #[test]
    fn probabilities_are_normalized() {
        let answer = DecisionAnswer::for_question(&tools(), [0.5, 0.5, 1.0]).unwrap();
        assert_eq!(answer.top(), "test");
        assert!(close(answer.confidence(), 0.5));
        let sum: f64 = answer.probabilities().iter().map(|p| p.probability).sum();
        assert!(close(sum, 1.0));
    }

    #[test]
    fn yes_no_answers() {
        let yes = DecisionAnswer::yes_no(0.9).unwrap();
        assert!(yes.is_yes());
        assert!(close(yes.confidence(), 0.9));
        let no = DecisionAnswer::yes_no(0.25).unwrap();
        assert!(!no.is_yes());
        assert_eq!(no.top(), NO);
        assert!(close(no.confidence(), 0.75));
        no.check_fits(&DecisionQuestion::yes_no("Done?").unwrap())
            .unwrap();
    }

    #[test]
    fn reported_confidence_overrides_top_probability() {
        let answer = DecisionAnswer::yes_no(0.8)
            .unwrap()
            .with_confidence(0.7)
            .unwrap();
        assert!(close(answer.confidence(), 0.7));
        assert!(close(answer.probability(YES).unwrap(), 0.8));
        assert_eq!(
            DecisionAnswer::yes_no(0.8).unwrap().with_confidence(1.5),
            Err(AnswerError::BadConfidence { value: 1.5 })
        );
    }

    #[test]
    fn invalid_answers_are_rejected() {
        assert_eq!(DecisionAnswer::new([]), Err(AnswerError::NoOptions));
        assert_eq!(
            DecisionAnswer::new([OptionProbability::new("a", 0.0)]),
            Err(AnswerError::ZeroMass)
        );
        assert!(matches!(
            DecisionAnswer::new([OptionProbability::new("a", f64::NAN)]),
            Err(AnswerError::BadProbability { .. })
        ));
        assert!(matches!(
            DecisionAnswer::new([
                OptionProbability::new("a", 0.5),
                OptionProbability::new("a", 0.5),
            ]),
            Err(AnswerError::BadLabel { .. })
        ));
        assert_eq!(
            DecisionAnswer::for_question(&tools(), [0.5, 0.5]),
            Err(AnswerError::WrongCount {
                expected: 3,
                got: 2
            })
        );
        assert!(matches!(
            DecisionAnswer::yes_no(-0.1),
            Err(AnswerError::BadProbability { .. })
        ));
    }

    #[test]
    fn answers_that_do_not_fit_the_question_are_caught() {
        let answer = DecisionAnswer::yes_no(0.9).unwrap();
        assert!(matches!(
            answer.check_fits(&tools()),
            Err(AnswerError::OptionMismatch { .. })
        ));
        let reordered = DecisionAnswer::new([
            OptionProbability::new("edit", 0.5),
            OptionProbability::new("read", 0.3),
            OptionProbability::new("test", 0.2),
        ])
        .unwrap();
        assert!(reordered.check_fits(&tools()).is_err());
    }

    #[test]
    fn answers_round_trip_through_json() {
        let answer = DecisionAnswer::for_question(&tools(), [0.25, 0.5, 0.25])
            .unwrap()
            .with_confidence(0.6)
            .unwrap();
        let json = serde_json::to_value(&answer).unwrap();
        assert_eq!(json["top"], "edit");
        assert_eq!(json["probabilities"][0]["option"], "read");
        assert_eq!(
            serde_json::from_value::<DecisionAnswer>(json).unwrap(),
            answer
        );
    }

    #[test]
    fn deserialization_validates_answers() {
        let bad_sum = serde_json::json!({
            "probabilities": [
                {"option": "yes", "probability": 0.9},
                {"option": "no", "probability": 0.9},
            ],
            "top": "yes",
            "confidence": 0.9,
        });
        assert!(serde_json::from_value::<DecisionAnswer>(bad_sum).is_err());

        let bad_top = serde_json::json!({
            "probabilities": [
                {"option": "yes", "probability": 0.1},
                {"option": "no", "probability": 0.9},
            ],
            "top": "yes",
            "confidence": 0.9,
        });
        let err = serde_json::from_value::<DecisionAnswer>(bad_top).unwrap_err();
        assert!(err.to_string().contains("most probable"), "{err}");

        // On a tie the first option is the top, as when constructing.
        let tied_second = serde_json::json!({
            "probabilities": [
                {"option": "yes", "probability": 0.5},
                {"option": "no", "probability": 0.5},
            ],
            "top": "no",
            "confidence": 0.5,
        });
        assert!(serde_json::from_value::<DecisionAnswer>(tied_second).is_err());
    }

    #[test]
    fn near_ties_pick_the_same_top_when_built_and_when_read_back() {
        let answer = DecisionAnswer::new([
            OptionProbability::new("a", 0.5 - 1e-12),
            OptionProbability::new("b", 0.5 + 1e-12),
        ])
        .unwrap();
        assert_eq!(answer.top(), "a");
        let json = serde_json::to_value(&answer).unwrap();
        assert_eq!(
            serde_json::from_value::<DecisionAnswer>(json).unwrap(),
            answer
        );
    }
}
