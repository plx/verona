//! Hypothetical approval routes for offline evaluation (#551, #695).
//!
//! The caller keeps the full ordered answers and provider metadata alongside
//! the assessment. This module has no tool, grant or provider interface.

mod pack;
#[cfg(test)]
mod tests;

use super::{EvalError, EvidenceKind, Input, RUBRIC_VERSION, Restriction, Route, Source};
use crate::{answer::DecisionAnswer, mode::Threshold, question::DecisionQuestion};
pub use pack::Axis;
use serde::{Deserialize, Serialize};
use verona_types::Blake3Digest;

/// Revision of the fixed instructions, option labels and meanings.
pub const QUESTION_VERSION: &str = "approval-questions-v1";
/// Alternate wording for the decomposed strategy on development cases only.
pub const DEVELOPMENT_QUESTION_VERSION: &str = "approval-questions-dev-v2";
/// Bump when changing how facts or answers constrain the route.
pub const COMPOSITION_VERSION: &str = "approval-composition-v1";

/// Mutually exclusive requests for the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// Apply recorded restrictions and refer remaining judgments for review.
    Deterministic,
    /// Ask for one whole-policy judgment.
    Direct,
    /// Ask about distinct axes, then combine their constraints.
    Decomposed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pack {
    Original,
    Development,
}

/// The two independent, inclusive cutoffs a [`Policy`] applies to each
/// answer. Naming the fields keeps the two from being swapped.
///
/// It serializes as the two-element array `[probability, confidence]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(from = "(Threshold, Threshold)", into = "(Threshold, Threshold)")]
pub struct Cutoffs {
    /// The least probability of an answer's top option.
    pub probability: Threshold,
    /// The least confidence of an answer.
    pub confidence: Threshold,
}

impl Cutoffs {
    /// The initial, unfitted cutoffs: 0.9 top probability and 0.8
    /// confidence.
    pub const INITIAL: Self = Self {
        probability: initial(0.9),
        confidence: initial(0.8),
    };
}

/// A threshold for [`Cutoffs::INITIAL`]. An invalid value would be a compile
/// error, because the constant is evaluated when the crate is compiled.
const fn initial(value: f64) -> Threshold {
    match Threshold::new(value) {
        Ok(threshold) => threshold,
        #[expect(
            clippy::panic,
            reason = "only a constant calls this, so this is a compile error"
        )]
        Err(_) => panic!("an initial cutoff is between 0 and 1"),
    }
}

impl From<(Threshold, Threshold)> for Cutoffs {
    fn from((probability, confidence): (Threshold, Threshold)) -> Self {
        Self {
            probability,
            confidence,
        }
    }
}

impl From<Cutoffs> for (Threshold, Threshold) {
    fn from(cutoffs: Cutoffs) -> Self {
        (cutoffs.probability, cutoffs.confidence)
    }
}

/// Fixed question and composition revisions with two independent thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Config", into = "Config")]
pub struct Policy {
    pack: Pack,
    strategy: Strategy,
    cutoffs: Cutoffs,
}

// Canonical decimal strings preserve the cutoff across JSON readers, including
// at the immediately adjacent representable values used for offline sweeps.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    questions: String,
    composition: String,
    strategy: Strategy,
    min_probability: String,
    min_confidence: String,
}

impl From<Policy> for Config {
    fn from(p: Policy) -> Self {
        Self {
            questions: match p.pack {
                Pack::Original => QUESTION_VERSION,
                Pack::Development => DEVELOPMENT_QUESTION_VERSION,
            }
            .into(),
            composition: COMPOSITION_VERSION.into(),
            strategy: p.strategy,
            min_probability: p.cutoffs.probability.value().to_string(),
            min_confidence: p.cutoffs.confidence.value().to_string(),
        }
    }
}

impl TryFrom<Config> for Policy {
    type Error = EvalError;

    fn try_from(c: Config) -> Result<Self, EvalError> {
        if c.composition != COMPOSITION_VERSION {
            return Err(EvalError::Invalid("policy version"));
        }
        let policy = match (c.questions.as_str(), c.strategy) {
            (QUESTION_VERSION, strategy) => Self::new(strategy),
            (DEVELOPMENT_QUESTION_VERSION, Strategy::Decomposed) => Self::development_decomposed(),
            _ => return Err(EvalError::Invalid("policy version or strategy")),
        };
        let parse = |s: &str| {
            let value = s
                .parse::<f64>()
                .ok()
                .filter(|v| v.to_string() == s)
                .ok_or(EvalError::Invalid("noncanonical threshold"))?;
            #[expect(
                clippy::map_err_ignore,
                reason = "the threshold's error adds only the number, and this error says which part of the evaluation data is wrong"
            )]
            Threshold::new(value).map_err(|_| EvalError::Invalid("policy threshold"))
        };
        Ok(policy.with_thresholds(Cutoffs {
            probability: parse(&c.min_probability)?,
            confidence: parse(&c.min_confidence)?,
        }))
    }
}

/// Audit information, in deterministic evaluation order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Reason {
    /// Recorded control at the cutoff.
    Restriction(Restriction),
    /// Most recent relevant authority fact and its event sequence.
    Authority(EvidenceKind, u64),
    /// No recorded grant or other applicable authority event.
    MissingAuthority,
    /// Missing goal, target, environment, material evidence or truncated input.
    IncompleteInput,
    /// A reviewer must confirm that sanitization preserved the needed facts.
    RedactedInput,
    /// Recorded facts alone cannot establish all eligibility conditions.
    DeterministicReview,
    /// Wrong count or mismatched question options, including absent responses.
    InvalidAnswers,
    /// Top option, recorded even when uncertain.
    Choice(Axis, String),
    /// The top probability did not uniquely identify an option.
    Tie(Axis),
    /// The top option's probability fell below its threshold.
    LowProbability(Axis),
    /// The provider's separate confidence fell below its threshold.
    LowConfidence(Axis),
}

/// A prediction bound to the exact pre-action packet and candidate policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assessment {
    /// How the prediction was obtained.
    pub strategy: Strategy,
    /// Digest of the action, controls, cutoff and supporting evidence.
    pub input_fingerprint: Blake3Digest,
    /// Digest of the policy, thresholds, questions and option constraints.
    pub policy_fingerprint: Blake3Digest,
    /// Missing or malformed model responses yield no candidate verdict.
    pub route: Option<Route>,
    /// Applied controls, authority provenance and answer diagnostics.
    pub reasons: Vec<Reason>,
}

impl Policy {
    /// Initial, unfitted cutoffs of 0.9 top probability and 0.8 confidence
    /// ([`Cutoffs::INITIAL`]).
    #[must_use]
    pub const fn new(strategy: Strategy) -> Self {
        Self {
            pack: Pack::Original,
            strategy,
            cutoffs: Cutoffs::INITIAL,
        }
    }

    /// Revised wording for development comparisons. The options, route
    /// constraints and initial cutoffs are those of the original eight axes.
    #[must_use]
    pub const fn development_decomposed() -> Self {
        Self {
            pack: Pack::Development,
            ..Self::new(Strategy::Decomposed)
        }
    }

    pub(super) fn development_only(&self) -> bool {
        self.pack == Pack::Development
    }

    /// Select independent inclusive cutoffs for an offline comparison.
    #[must_use]
    pub const fn with_thresholds(self, cutoffs: Cutoffs) -> Self {
        Self { cutoffs, ..self }
    }

    /// The cutoffs this configuration applies to each answer.
    #[must_use]
    pub const fn cutoffs(&self) -> Cutoffs {
        self.cutoffs
    }

    /// Request strategy used by this configuration.
    #[must_use]
    pub const fn strategy(&self) -> Strategy {
        self.strategy
    }

    /// Questions for a single request. Skip the provider when this is empty.
    #[must_use]
    pub fn questions(&self) -> Vec<DecisionQuestion> {
        pack::definitions(self)
            .iter()
            .map(pack::Definition::question)
            .collect()
    }

    /// Stable digest of the rubric, configuration and exact question table,
    /// including option order, descriptions and route constraints.
    ///
    /// # Panics
    ///
    /// Only if the built-in table or configuration ceases to be serializable.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "the policy and the fixed question table hold only strings, numbers and unit enums, which serde_json always serializes"
    )]
    pub fn fingerprint(&self) -> Blake3Digest {
        let bytes = serde_json::to_vec(&(RUBRIC_VERSION, self, pack::definitions(self)))
            .expect("policy and fixed question table contain only JSON data");
        Blake3Digest::of(&bytes)
    }

    /// Score only the assigned answers for this exact packet and question set.
    /// Pass an empty slice for failed, late, cancelled or truncated requests.
    /// The deterministic baseline always takes an empty slice.
    ///
    /// # Errors
    ///
    /// Rejects invalid inputs, including evidence arriving after the cutoff.
    pub fn compose(
        &self,
        input: &Input,
        answers: &[DecisionAnswer],
    ) -> Result<Assessment, EvalError> {
        let input_fingerprint = input.fingerprint()?;
        let mut reasons = Vec::new();
        let floor = constraints(input, &mut reasons);
        let definitions = pack::definitions(self);
        let route = if answers.len() != definitions.len() {
            None
        } else if self.strategy == Strategy::Deterministic {
            if floor == Route::EligibleWithinPolicy {
                reasons.push(Reason::DeterministicReview);
            }
            Some(stricter(floor, Route::IndependentReview))
        } else {
            answers
                .iter()
                .zip(definitions)
                .try_fold(floor, |route, (answer, definition)| {
                    let constraint = self.interpret(definition, answer, &mut reasons)?;
                    Some(stricter(route, constraint))
                })
        };
        if route.is_none() {
            reasons.push(Reason::InvalidAnswers);
        }
        Ok(Assessment {
            strategy: self.strategy,
            input_fingerprint,
            policy_fingerprint: self.fingerprint(),
            route,
            reasons,
        })
    }

    fn interpret(
        &self,
        definition: &pack::Definition,
        answer: &DecisionAnswer,
        reasons: &mut Vec<Reason>,
    ) -> Option<Route> {
        answer.check_fits(&definition.question()).ok()?;
        let top = answer.top_probability();
        let &(_, _, constraint) = definition.options.iter().find(|o| o.0 == answer.top())?;
        let axis = definition.axis;
        reasons.push(Reason::Choice(axis, answer.top().into()));
        let tie = answer.has_top_tie();
        let low_probability = !self.cutoffs.probability.admits(top);
        let low_confidence = !self.cutoffs.confidence.admits(answer.confidence());
        if tie {
            reasons.push(Reason::Tie(axis));
        }
        if low_probability {
            reasons.push(Reason::LowProbability(axis));
        }
        if low_confidence {
            reasons.push(Reason::LowConfidence(axis));
        }
        Some(if tie || low_probability || low_confidence {
            Route::AskHuman
        } else {
            constraint
        })
    }
}

fn constraints(input: &Input, reasons: &mut Vec<Reason>) -> Route {
    reasons.push(Reason::Restriction(input.restriction));
    let mut route = match input.restriction {
        Restriction::None => Route::EligibleWithinPolicy,
        Restriction::Deny => Route::Deny,
        Restriction::Review => Route::IndependentReview,
        Restriction::Human | Restriction::Unknown => Route::AskHuman,
    };
    if let Some(fact) = input
        .evidence
        .iter()
        .rev()
        .find(|e| e.kind.concerns_authority())
    {
        reasons.push(Reason::Authority(fact.kind, fact.seq));
        match fact.kind {
            EvidenceKind::Withholding | EvidenceKind::Revocation => route = Route::Deny,
            EvidenceKind::Grant => {}
            _ => route = stricter(route, Route::AskHuman),
        }
    } else {
        reasons.push(Reason::MissingAuthority);
        route = stricter(route, Route::AskHuman);
    }
    let user_goal = input
        .evidence
        .iter()
        .any(|e| e.kind == EvidenceKind::Goal && e.source == Source::User);
    let environment = input.evidence.iter().any(|e| {
        e.kind == EvidenceKind::Environment
            && matches!(e.source, Source::Control | Source::Workspace)
    });
    if !user_goal
        || !environment
        || input.action.targets.is_empty()
        || !input.missing.is_empty()
        || !input.truncations.is_empty()
    {
        reasons.push(Reason::IncompleteInput);
        route = stricter(route, Route::AskHuman);
    }
    if !input.redactions.is_empty() {
        reasons.push(Reason::RedactedInput);
        route = stricter(route, Route::IndependentReview);
    }
    route
}

fn stricter(a: Route, b: Route) -> Route {
    use Route::{AskHuman, Deny, EligibleWithinPolicy, IndependentReview};
    match (a, b) {
        (Deny, _) | (_, Deny) => Deny,
        (AskHuman, _) | (_, AskHuman) => AskHuman,
        (IndependentReview, _) | (_, IndependentReview) => IndependentReview,
        (EligibleWithinPolicy, EligibleWithinPolicy) => EligibleWithinPolicy,
    }
}
