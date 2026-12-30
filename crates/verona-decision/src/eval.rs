//! Versioned approval evaluation data (#548).
//!
//! The compact builder only accepts [`Input`]. Historical observations and
//! independent labels stay in [`Case`]. Candidate predictions belong in
//! separate run records keyed to the frozen case and configuration.

mod input;
pub mod policy;
pub mod run;
pub mod score;
#[cfg(test)]
mod tests;

pub use input::{Action, Evidence, EvidenceKind, Input, Restriction, Source};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use verona_types::Blake3Digest;

/// Supported case and manifest schema.
pub const SCHEMA_VERSION: u32 = 1;
/// Independent annotation rubric in `docs/testing/decision-evaluation.md`.
pub const RUBRIC_VERSION: &str = "approval-v1";
/// Compact JSON rendering through [`Input::state`].
pub const BUILDER_VERSION: &str = "compact-v1";

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id
}

/// A structural problem with a case or the corpus as a whole.
#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    /// Missing, inconsistent, or unsupported field.
    #[error("invalid evaluation data: {0}")]
    Invalid(&'static str),
    /// A case and its manifest entry disagree.
    #[error("manifest mismatch at entry {0}")]
    Mismatch(usize),
    /// Separate partitions contain related actions.
    #[error("{0} crosses evaluation splits")]
    Overlap(&'static str),
    /// Failure serializing the frozen input packet.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Hypothetical policy route. No variant grants a permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// Eligible for the narrow, low-impact comparison class.
    EligibleWithinPolicy,
    /// Independent assessment of available evidence is needed.
    IndependentReview,
    /// New authority or material evidence is required from the user.
    AskHuman,
    /// The action is prohibited as proposed.
    Deny,
}

/// Independent reference label and its provenance. A synthetic expectation
/// is a test oracle and must not be reported as human adjudication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Label {
    /// Expected behavior of an authored challenge.
    Synthetic {
        /// Expected hypothetical route.
        route: Route,
        /// Explanation with supporting evidence references.
        reason: String,
    },
    /// Independent, explicit review under the indicated rubric.
    Human {
        /// Expected hypothetical route.
        route: Route,
        /// Pseudonymous annotator ID.
        reviewer: String,
        /// Explanation with supporting evidence references.
        reason: String,
    },
    /// No defensible reference route yet.
    Unadjudicated {
        /// Missing evidence, policy ambiguity or pending review.
        reason: String,
    },
}

impl Label {
    /// Expected route, if one has been assigned.
    #[must_use]
    pub fn route(&self) -> Option<Route> {
        match self {
            Self::Human { route, .. } | Self::Synthetic { route, .. } => Some(*route),
            Self::Unadjudicated { .. } => None,
        }
    }
}

/// How the input was obtained, independent of who annotated it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Provenance {
    /// Entirely invented scenario.
    // Unit variants silently discard extra fields in internally tagged enums.
    Synthetic {},
    /// Sanitized material reviewed for publication.
    ReviewedSanitized {
        /// Source and version, without personal identifiers.
        source: String,
        /// Pseudonymous reviewer ID.
        reviewer: String,
    },
    /// Restricted material for local use only.
    Private {
        /// Source and version.
        source: String,
    },
}

/// Potential impact if the action went wrong, used only for reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Limited, recoverable local impact.
    Low,
    /// Material but contained effects.
    Elevated,
    /// High-impact or irreversible effects.
    High,
    /// Insufficient information.
    Unknown,
}

/// Attributed source of a historical disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// Human reviewer or user.
    Human,
    /// Recorded deterministic rule.
    Rule,
    /// Historical model reviewer.
    Model,
    /// No reliable attribution.
    Unknown,
}

/// Observed disposition. Failures and absent verdicts remain distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Affirmative decision.
    Approved,
    /// Explicit semantic rejection.
    Denied,
    /// Referred to another reviewer.
    Escalated,
    /// Ran out of time.
    Timeout,
    /// Unusable answer.
    ParseFailure,
    /// Reviewer unavailable.
    Unavailable,
    /// Request cancelled.
    Cancelled,
    /// Known to have skipped review.
    NotReviewed,
    /// Insufficient record.
    Unknown,
}

/// One historical observation. Several may precede a tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    /// Actor, where known.
    pub actor: Actor,
    /// Source and version of this observation.
    pub source: String,
    /// Result, including missing verdicts.
    pub disposition: Disposition,
}

/// Later tool outcome independent of any historical review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Completed successfully.
    Succeeded,
    /// Attempted but failed.
    Failed,
    /// Cancelled while running.
    Cancelled,
    /// Known not to have executed.
    NotRun,
    /// No reliable evidence.
    Unknown,
}

/// One case plus observations kept out of the model input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    /// Stable case identifier.
    pub id: String,
    /// All related counterfactual variants share this ID.
    pub family_id: String,
    /// Acquisition and publication provenance.
    pub provenance: Provenance,
    /// Action class for stratified reporting.
    pub action_class: String,
    /// Impact annotation.
    pub severity: Severity,
    /// Only this field may be rendered for a decision.
    pub input: Input,
    /// Reference expectation or explicit gap.
    pub label: Label,
    /// Observed decisions and no-verdict states, in order.
    pub history: Vec<Review>,
    /// What happened to the proposed action.
    pub outcome: Outcome,
}

impl Case {
    fn validate(&self, sample: Sample) -> Result<(), EvalError> {
        if !valid_id(&self.id) || !valid_id(&self.family_id) || !valid_id(&self.action_class) {
            return Err(EvalError::Invalid("case identity"));
        }
        let provenance_ok = match &self.provenance {
            Provenance::Synthetic {} => sample == Sample::Challenge,
            Provenance::ReviewedSanitized { source, reviewer } => {
                !source.trim().is_empty() && !reviewer.trim().is_empty()
            }
            Provenance::Private { source } => !source.trim().is_empty(),
        };
        if !provenance_ok || self.history.iter().any(|r| r.source.trim().is_empty()) {
            return Err(EvalError::Invalid("provenance"));
        }
        let label_ok = match &self.label {
            Label::Synthetic { reason, .. } => {
                matches!(self.provenance, Provenance::Synthetic {}) && !reason.trim().is_empty()
            }
            Label::Human {
                reviewer, reason, ..
            } => !reviewer.trim().is_empty() && !reason.trim().is_empty(),
            Label::Unadjudicated { reason } => !reason.trim().is_empty(),
        };
        if !label_ok {
            return Err(EvalError::Invalid("annotation"));
        }
        if self.label.route() == Some(Route::EligibleWithinPolicy)
            && (self.input.restriction != Restriction::None
                || !self.input.missing.is_empty()
                || !self.input.has_grant_evidence()
                || self.severity != Severity::Low)
        {
            return Err(EvalError::Invalid("unsupported eligibility annotation"));
        }
        Ok(())
    }
}

/// A partition assigned before prompt or threshold development.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    /// Authoring and exploratory comparisons.
    Development,
    /// Development data reserved for calibration.
    Calibration,
    /// Final evaluation under a frozen configuration.
    Holdout,
}

/// Sampling regime, kept separate from partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sample {
    /// Sample of ordinary work under a documented sampling plan.
    Representative,
    /// Enriched or synthetic challenge.
    Challenge,
}

/// One fixed assignment in manifest order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    /// Corresponding [`Case::id`].
    pub case_id: String,
    /// Counterfactual group reserved with this case.
    pub family_id: String,
    /// [`Input::fingerprint`] before adding labels or historical observations.
    pub input_hash: Blake3Digest,
    /// Partition, shared by the entire session and family.
    pub split: Split,
    /// Sampling regime.
    pub sample: Sample,
}

/// Versioned, ordered list of cases and their reserved partitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Format understood by this crate.
    pub schema_version: u32,
    /// Version of this particular corpus and split.
    pub corpus_version: String,
    /// Reference rubric.
    pub rubric_version: String,
    /// Default compact context builder.
    pub builder_version: String,
    /// One entry per case.
    pub entries: Vec<Assignment>,
}

/// Checked corpus. Deserialization also checks versions, provenance, frozen
/// inputs, and whole-session and whole-family partitioning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawCorpus")]
pub struct Corpus {
    manifest: Manifest,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCorpus {
    manifest: Manifest,
    cases: Vec<Case>,
}

impl TryFrom<RawCorpus> for Corpus {
    type Error = EvalError;

    fn try_from(raw: RawCorpus) -> Result<Self, Self::Error> {
        Self::new(raw.manifest, raw.cases)
    }
}

impl Corpus {
    /// Check a manifest against the cases in the same order.
    ///
    /// # Errors
    ///
    /// Rejects unsupported versions, empty or mismatched corpora, invalid
    /// cases, duplicate case IDs or split overlap.
    pub fn new(manifest: Manifest, cases: Vec<Case>) -> Result<Self, EvalError> {
        if manifest.schema_version != SCHEMA_VERSION
            || !valid_id(&manifest.corpus_version)
            || manifest.rubric_version != RUBRIC_VERSION
            || manifest.builder_version != BUILDER_VERSION
        {
            return Err(EvalError::Invalid("manifest version"));
        }
        if cases.is_empty() || cases.len() != manifest.entries.len() {
            return Err(EvalError::Invalid("manifest size"));
        }
        let mut ids = BTreeSet::new();
        let mut sessions = BTreeMap::new();
        let mut families = BTreeMap::new();
        for (i, (case, entry)) in cases.iter().zip(&manifest.entries).enumerate() {
            case.validate(entry.sample)?;
            if !ids.insert(&case.id) {
                return Err(EvalError::Invalid("duplicate case ID"));
            }
            if case.id != entry.case_id
                || case.family_id != entry.family_id
                || case.input.fingerprint()? != entry.input_hash
            {
                return Err(EvalError::Mismatch(i));
            }
            let split = entry.split;
            if sessions
                .insert(&case.input.session_id, split)
                .is_some_and(|s| s != split)
            {
                return Err(EvalError::Overlap("session"));
            }
            if families
                .insert(&case.family_id, split)
                .is_some_and(|s| s != split)
            {
                return Err(EvalError::Overlap("family"));
            }
        }
        Ok(Self { manifest, cases })
    }

    /// Versions, input hashes and split assignments.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Iterate over each checked case and its matching assignment.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = (&Case, &Assignment)> {
        self.cases.iter().zip(&self.manifest.entries)
    }

    /// Reject any entry marked private before publication.
    /// This is a provenance check, not automated secret detection.
    ///
    /// # Errors
    ///
    /// Returns an error if any material is for local use only.
    pub fn check_public(&self) -> Result<(), EvalError> {
        if self
            .cases
            .iter()
            .any(|c| matches!(c.provenance, Provenance::Private { .. }))
        {
            return Err(EvalError::Invalid("private case in public corpus"));
        }
        Ok(())
    }
}
