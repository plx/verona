//! Host facts and checked evidence for a native operation (#1590).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_model::id::{ObjectRef, OperationId};
use verona_types::resource::{ResourceLabel, ResourceName};
use verona_types::{Blake3Digest, ByteSize};

use super::{ToolContent, ToolResult};
use crate::tool::{ModeIdentity, NativeMode};
use crate::validate::{NativeSchema, SchemaBoundary};

/// What the host observed. An error after launch does not imply a safe retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    /// Authorization or validation prevented execution.
    Rejected,
    /// The selected implementation could not start.
    LaunchFailure,
    /// The operation supplied a conforming success value.
    Success,
    /// A checked application error.
    DomainFailure,
    /// A malformed exchange.
    ProtocolFailure,
    /// Execution itself failed, for example with a nonzero exit.
    ExecutionFailure,
    /// A claimed success was absent or violated its contract.
    OutputContractFailure,
    /// Cancellation or timeout interrupted execution.
    Interrupted,
}

/// What is known about effects independently of the reported outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectCertainty {
    /// The host established that execution never started.
    NotStarted,
    /// The implementation confirmed its effects.
    Known,
    /// External changes remain possible.
    Unknown,
}

/// How much of its source an operation actually examined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceCompleteness {
    /// Examined the whole source.
    Complete,
    /// The scan stopped early or its source changed.
    Incomplete,
    /// No scan fact is available.
    #[default]
    Unknown,
}

/// A host implementation's report before the scheduler binds it to an operation.
/// These observations cannot be supplied by deserializing a tool response.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutionObservation {
    /// The status and certainty reported together by the implementation.
    pub execution: Option<(ExecutionStatus, EffectCertainty)>,
    /// The version of the source at capture time, independent of the value.
    pub version: Option<Blake3Digest>,
    /// Completeness of the source scan.
    pub completeness: SourceCompleteness,
}

/// The contract for a checked value. Two inline declarations may share a
/// package and label while describing different JSON shapes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuccessContract {
    /// Schema export or tool declaring the inline contract.
    pub label: ResourceLabel,
    /// Frozen revision of the owner and its dependencies.
    pub revision: Blake3Digest,
    /// Digest of the canonical schema, including definitions and annotations.
    pub schema: Blake3Digest,
}

impl SuccessContract {
    /// Capture the schema selected by a checked mode.
    #[must_use]
    pub fn of(schema: &NativeSchema) -> Self {
        Self {
            label: schema.label().clone(),
            revision: schema.revision(),
            schema: Blake3Digest::of(schema.canonical().to_string().as_bytes()),
        }
    }

    /// A historical view must accept this exact output contract.
    #[must_use]
    pub fn matches(&self, schema: &NativeSchema) -> bool {
        schema.boundary() == SchemaBoundary::Success && *self == Self::of(schema)
    }
}

/// Retention is independent of both execution status and scan completeness.
/// Only the first two variants can supply an authoritative value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "retention", rename_all = "snake_case")]
pub enum CheckedEvidence {
    /// Complete checked JSON, including an explicit JSON null.
    Inline {
        /// The value itself.
        value: Value,
    },
    /// One complete immutable JSON object in the operation's project store.
    Object {
        /// Host-created content address.
        object_ref: ObjectRef,
        /// Expected full length of the checked JSON.
        bytes: ByteSize,
    },
    /// The host declined to retain an oversized result.
    OverLimit {
        /// Encoded length of the full value.
        bytes: ByteSize,
        /// The configured retention ceiling.
        limit: ByteSize,
    },
    /// The complete original value could not safely be kept.
    Redacted,
    /// The evidence store could not retain the value.
    Unavailable,
    /// No conforming success was returned.
    None,
}

/// Host-owned facts recorded with a native operation's terminal event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeResult {
    /// The original operation. A later inspection cannot create another call.
    pub operation_id: OperationId,
    /// Selected static signature and implementation.
    pub mode: ModeIdentity,
    /// Logical alias used in the original view context.
    pub alias: ResourceName,
    /// Bound result contract.
    pub contract: SuccessContract,
    /// Host-observed outcome.
    pub status: ExecutionStatus,
    /// Independent certainty about effects.
    pub effects: EffectCertainty,
    /// Source identity when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_version: Option<Blake3Digest>,
    /// Scope of the original scan.
    pub completeness: SourceCompleteness,
    /// The retained value or a reason why it is absent.
    pub evidence: CheckedEvidence,
}

impl ToolResult {
    /// Report an implementation's execution status and certainty about effects.
    /// Only a native registration can promote this to a stored receipt.
    #[must_use]
    pub fn with_execution(mut self, status: ExecutionStatus, effects: EffectCertainty) -> Self {
        self.observation.get_or_insert_default().execution = Some((status, effects));
        self
    }

    /// Report the captured source's identity and coverage before presentation.
    #[must_use]
    pub fn with_source(
        mut self,
        version: Option<Blake3Digest>,
        completeness: SourceCompleteness,
    ) -> Self {
        let observation = self.observation.get_or_insert_default();
        observation.version = version;
        observation.completeness = completeness;
        self
    }

    /// Read transient host facts before settlement.
    #[must_use]
    pub fn observation(&self) -> ExecutionObservation {
        self.observation.as_deref().copied().unwrap_or_default()
    }

    /// Remove the transient facts once the scheduler owns them.
    #[must_use]
    pub fn take_observation(&mut self) -> ExecutionObservation {
        self.observation.take().map_or_default(|facts| *facts)
    }

    // A tool can never supply a stored receipt or an object reference.
    // Validate the value before observers, hooks or presentation see it.
    pub(crate) fn after_call(mut self, mode: Option<&NativeMode>) -> Self {
        self.native = None;
        let Some(mode) = mode else {
            self.observation = None;
            return self;
        };
        self.rendering = None;
        self.mcp_tool = None;
        let fallback = if self.is_error {
            ExecutionStatus::DomainFailure
        } else {
            ExecutionStatus::Success
        };
        let (status, effects) = self
            .observation()
            .execution
            .unwrap_or((fallback, EffectCertainty::Unknown));
        if self.is_error && status != ExecutionStatus::Success {
            self.structured = None;
            self.content
                .retain(|part| matches!(part, ToolContent::Text { .. }));
            return self.with_execution(status, effects);
        }
        self.content.clear();
        // An invalid value can contain private source data. Report the
        // contract failure without exposing the value or rendering it.
        if !self.is_error
            && status == ExecutionStatus::Success
            && effects != EffectCertainty::NotStarted
            && self
                .structured
                .as_ref()
                .is_some_and(|value| mode.success().validate(value).is_ok())
        {
            return self.with_execution(status, effects);
        }
        self.is_error = true;
        self.structured = None;
        self.content.push(ToolContent::text(
            "The tool did not return a valid success value.",
        ));
        self.with_execution(ExecutionStatus::OutputContractFailure, effects)
    }
}
