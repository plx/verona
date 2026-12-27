//! Bind observed native outcomes and checked values to operation receipts (#1590).

use verona_context::spill::{EvidenceError, SpilledResult, Spiller};
use verona_tools::result::{
    CheckedEvidence, EffectCertainty, ExecutionStatus, NativeResult, SuccessContract, ToolContent,
    ToolError, ToolResult,
};
use verona_tools::tool::NativeMode;

use super::{End, Pending, SchedulerConfig, redact};

pub(super) fn outcome(value: Result<ToolResult, ToolError>) -> (ToolResult, End) {
    let result = match value {
        Ok(result) => result,
        Err(error) => {
            let pair = match &error {
                ToolError::Cancelled | ToolError::Timeout { .. } => {
                    (ExecutionStatus::Interrupted, EffectCertainty::Unknown)
                }
                ToolError::InvalidArguments { .. } => {
                    (ExecutionStatus::Rejected, EffectCertainty::NotStarted)
                }
                ToolError::PermissionDenied { .. } | ToolError::Failed { .. } => {
                    (ExecutionStatus::ExecutionFailure, EffectCertainty::Unknown)
                }
            };
            error.into_result().with_execution(pair.0, pair.1)
        }
    };
    let end = match result.observation().execution {
        Some((ExecutionStatus::Interrupted, EffectCertainty::Unknown)) => End::Unknown,
        Some((ExecutionStatus::Interrupted, _)) => End::Cancelled,
        _ => End::Known,
    };
    (result, end)
}

pub(super) fn not_started(result: ToolResult, end: End) -> (ToolResult, End) {
    let status = match end {
        End::Known => ExecutionStatus::LaunchFailure,
        End::Cancelled | End::Unknown => ExecutionStatus::Interrupted,
    };
    (
        result.with_execution(status, EffectCertainty::NotStarted),
        end,
    )
}

// The registry validated a success before any observer saw it. The scheduler
// may still refuse to retain it after applying its credential policy.
pub(super) fn settle(
    scheduler: &SchedulerConfig,
    spiller: &Spiller,
    op: &Pending<'_>,
    mode: &NativeMode,
    end: End,
    result: ToolResult,
) -> SpilledResult {
    let original = (!scheduler.secrets.is_empty()).then(|| result.structured.clone());
    let mut result = redact::result(&scheduler.secrets, result);
    // Check both decoded fields and the encoded JSON. An encoded escape
    // or a match spanning several fields can be absent from either alone.
    let secrets = original.is_some_and(|before| {
        before != result.structured
            || before.as_ref().is_some_and(|value| {
                scheduler
                    .secrets
                    .contains_bytes(value.to_string().as_bytes())
            })
    });
    let observed = result.take_observation();
    let (mut status, effects) = if op.denied.is_some() {
        (ExecutionStatus::Rejected, EffectCertainty::NotStarted)
    } else {
        observed.execution.unwrap_or(match end {
            End::Known => (ExecutionStatus::ExecutionFailure, EffectCertainty::Unknown),
            // Cancellation before the scheduler started its batch.
            End::Cancelled => (ExecutionStatus::Interrupted, EffectCertainty::NotStarted),
            End::Unknown => (ExecutionStatus::Interrupted, EffectCertainty::Unknown),
        })
    };
    let value = result.structured.take();
    let evidence = if status != ExecutionStatus::Success {
        CheckedEvidence::None
    } else if secrets {
        CheckedEvidence::Redacted
    } else if let Some(value) = &value {
        match spiller.retain_evidence(mode.success(), value, scheduler.evidence) {
            Ok(evidence) => evidence,
            // A failed storage write must not lose the operation's status
            // or make an already executed call appear safe to repeat.
            Err(EvidenceError::Store(_) | EvidenceError::Encode(_)) => CheckedEvidence::Unavailable,
            // An altered or incompatible value cannot be a checked success.
            Err(
                EvidenceError::Contract(_)
                | EvidenceError::Mismatch
                | EvidenceError::Decode(_)
                | EvidenceError::Unavailable,
            ) => {
                status = ExecutionStatus::OutputContractFailure;
                CheckedEvidence::None
            }
        }
    } else {
        status = ExecutionStatus::OutputContractFailure;
        CheckedEvidence::None
    };
    let receipt = NativeResult {
        operation_id: op.id,
        mode: mode.identity().clone(),
        alias: mode.alias().clone(),
        contract: SuccessContract::of(mode.success()),
        status,
        effects,
        source_version: observed.version,
        completeness: observed.completeness,
        evidence,
    };
    // Presentation is a separate bounded copy. Do not place the receipt,
    // structured value or another spill of the same JSON in a provider block.
    let name = op.call.name.as_str();
    let text = match (&receipt.evidence, value) {
        (CheckedEvidence::Inline { .. } | CheckedEvidence::Object { .. }, Some(value)) => {
            let text = match value {
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            };
            if spiller.fit_preview(name, &text).len() == text.len() {
                text
            } else {
                "The complete checked result was retained. It exceeds the display limit.".into()
            }
        }
        (CheckedEvidence::OverLimit { .. }, _) => {
            "The checked result exceeded the retention limit.".into()
        }
        (CheckedEvidence::Redacted, _) => {
            "The checked result contained sensitive data and was withheld.".into()
        }
        (CheckedEvidence::Unavailable, _) => "The checked result could not be retained.".into(),
        _ if result.is_error => result.joined_text(),
        _ => "The tool did not return a valid success value.".into(),
    };
    result.content = vec![ToolContent::text(spiller.fit_preview(name, &text))];
    result.is_error = status != ExecutionStatus::Success;
    result.native = Some(Box::new(receipt));
    SpilledResult {
        result: redact::result(&scheduler.secrets, result),
        record: None,
    }
}
