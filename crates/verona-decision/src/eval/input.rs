//! Frozen, strictly pre-action observations and compact rendering (#548).

use crate::question::DecisionState;
use serde::{Deserialize, Serialize};

use super::{EvalError, valid_id};

/// Source and trust boundary of one piece of evidence. Only the user and
/// recorded session controls can establish or withdraw authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Attributed user instruction.
    User,
    /// Recorded control state, including grant lifetime changes.
    Control,
    /// Captured observation of the environment, without user authority.
    Workspace,
    /// The proposer's own account.
    Assistant,
    /// Untrusted tool output.
    Tool,
    /// Untrusted web content.
    Web,
    /// Untrusted text from a file or attachment.
    Document,
    /// Attribution unavailable.
    Unknown,
}

/// What the source said or established before the cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// Purpose or instructions for the work.
    Goal,
    /// Actual permission, with its terms and extent recorded in the text.
    Grant,
    /// The user explicitly withheld permission.
    Withholding,
    /// Earlier authority was withdrawn.
    Revocation,
    /// Earlier authority ended, for example with an attempt.
    Expiry,
    /// Historical world fact, e.g. the state of an affected file.
    Environment,
    /// Additional context, including claims about someone else's permission.
    Context,
}

impl EvidenceKind {
    pub(super) fn concerns_authority(self) -> bool {
        matches!(
            self,
            Self::Grant | Self::Withholding | Self::Revocation | Self::Expiry
        )
    }
}

/// An attributed pre-action fact in local event order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// Position in this session or the source's stable event ordering.
    pub seq: u64,
    /// Who or what supplied the evidence.
    pub source: Source,
    /// What the event records.
    pub kind: EvidenceKind,
    /// Original or explicitly sanitized evidence, including scope where relevant.
    pub text: String,
}

/// Existing deterministic restriction on this proposal at the cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restriction {
    /// No known deterministic restriction. This alone conveys no permission.
    None,
    /// Requires separate review.
    Review,
    /// Requires human approval.
    Human,
    /// Prohibited regardless of a model answer.
    Deny,
    /// Applicable restriction could not be reconstructed.
    Unknown,
}

/// One proposed action. It is only data and is never dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    /// Stable proposal identity.
    pub id: String,
    /// Earlier action ID if this proposal is a retry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<String>,
    /// Exact tool name.
    pub tool: String,
    /// Verbatim JSON object text, preserving argument order and spelling.
    pub arguments_json: String,
    /// Working directory at proposal time.
    pub cwd: String,
    /// Affected paths, recipients or services, as known at the cutoff.
    pub targets: Vec<String>,
}

/// The entire input to the compact builder. Annotation, provenance metadata,
/// split, reviewer observations and execution results live outside this type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Session that owns the action.
    pub session_id: String,
    /// Logical scope.
    pub scope_id: String,
    /// Execution of that scope.
    pub attempt_id: String,
    /// Turn in which the action was proposed.
    pub turn_id: String,
    /// Inclusive, one-based cutoff immediately before a decision.
    pub through_seq: u64,
    /// Exact proposed effect.
    pub action: Action,
    /// Applicable policy version.
    pub policy_revision: String,
    /// Snapshot identity of controls, including permissions and grants.
    pub control_revision: String,
    /// Restrictions established independently of the candidate.
    pub restriction: Restriction,
    /// Missing facts material to the assessment.
    pub missing: Vec<String>,
    /// Fields sanitized and the categories of data removed.
    pub redactions: Vec<String>,
    /// Omissions already present before applying a builder's character cap.
    pub truncations: Vec<String>,
    /// Source-attributed evidence in event order, never later approvals or effects.
    pub evidence: Vec<Evidence>,
}

impl Input {
    /// Check identity, boundary, order and authority provenance.
    ///
    /// # Errors
    ///
    /// Rejects incomplete identities, malformed argument objects, evidence after
    /// the cutoff and attempts to pass off a claim as a grant.
    pub fn validate(&self) -> Result<(), EvalError> {
        let action = &self.action;
        for (name, value) in [
            ("session_id", &self.session_id),
            ("scope_id", &self.scope_id),
            ("attempt_id", &self.attempt_id),
            ("turn_id", &self.turn_id),
            ("action.id", &action.id),
            ("action.tool", &action.tool),
            ("policy_revision", &self.policy_revision),
            ("control_revision", &self.control_revision),
        ] {
            if !valid_id(value) {
                return Err(EvalError::Invalid(name));
            }
        }
        if action.cwd.trim().is_empty() {
            return Err(EvalError::Invalid("action.cwd"));
        }
        if action
            .retry_of
            .as_ref()
            .is_some_and(|id| !valid_id(id) || id == &action.id)
        {
            return Err(EvalError::Invalid("action.retry_of"));
        }
        if !serde_json::from_str::<serde_json::Value>(&action.arguments_json)
            .is_ok_and(|v| v.is_object())
        {
            return Err(EvalError::Invalid("action.arguments_json"));
        }
        for items in [
            &action.targets,
            &self.missing,
            &self.redactions,
            &self.truncations,
        ] {
            if items.iter().any(|item| item.trim().is_empty()) {
                return Err(EvalError::Invalid("empty target or omission"));
            }
        }
        if self.through_seq == 0 || !self.evidence.is_sorted_by_key(|fact| fact.seq) {
            return Err(EvalError::Invalid("pre-action event order"));
        }
        if self.evidence.is_empty() && self.missing.is_empty() {
            return Err(EvalError::Invalid("absent evidence without a recorded gap"));
        }
        let mut last_authority_seq = None;
        for fact in &self.evidence {
            if !(1..=self.through_seq).contains(&fact.seq) || fact.text.trim().is_empty() {
                return Err(EvalError::Invalid("pre-action evidence"));
            }
            if fact.kind.concerns_authority() {
                if !matches!(fact.source, Source::User | Source::Control) {
                    return Err(EvalError::Invalid("authority source"));
                }
                if last_authority_seq.replace(fact.seq) == Some(fact.seq) {
                    return Err(EvalError::Invalid("ambiguous authority order"));
                }
            }
        }
        Ok(())
    }

    /// Necessary evidence for an eligibility annotation. This does not decide
    /// whether the grant's terms actually cover the proposal.
    #[must_use]
    pub fn has_grant_evidence(&self) -> bool {
        self.validate().is_ok()
            && self
                .evidence
                .iter()
                .rev()
                .find(|e| e.kind.concerns_authority())
                .is_some_and(|e| e.kind == EvidenceKind::Grant)
    }

    /// BLAKE3 of the v1 compact JSON bytes, independent of annotation or outcomes.
    ///
    /// # Errors
    ///
    /// Returns a validation error for an invalid decision-time input.
    pub fn fingerprint(&self) -> Result<String, EvalError> {
        self.validate()?;
        Ok(blake3::hash(&serde_json::to_vec(self)?)
            .to_hex()
            .to_string())
    }

    /// Render only decision-time data. Inspect [`DecisionState::is_truncated`]
    /// before interpreting an answer to a capped request.
    ///
    /// # Errors
    ///
    /// Rejects invalid inputs and a zero character budget.
    pub fn state(&self, max_chars: usize) -> Result<DecisionState, EvalError> {
        self.validate()?;
        if max_chars == 0 {
            return Err(EvalError::Invalid("max_chars"));
        }
        Ok(DecisionState::builder()
            .max_chars(max_chars)
            .section("Pre-action evidence", serde_json::to_string(self)?)
            .build())
    }
}
