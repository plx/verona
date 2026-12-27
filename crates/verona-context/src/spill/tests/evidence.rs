//! A complete checked value is independent of presentation limits (#1590).

use verona_tools::context::test_operation_id;
use verona_tools::result::{
    CheckedEvidence, EffectCertainty, ExecutionStatus, NativeResult, SourceCompleteness,
    SuccessContract,
};
use verona_tools::tool::ModeIdentity;
use verona_tools::validate::{NativeSchema, SchemaBoundary, SchemaCache};

use super::*;

fn schema(kind: &str) -> NativeSchema {
    SchemaCache::new()
        .native(
            &"@local//echo:answer".parse().unwrap(),
            Blake3Digest::of(b"revision"),
            SchemaBoundary::Success,
            json!({"type":kind}).to_string().as_bytes(),
        )
        .unwrap()
}

fn receipt(schema: &NativeSchema, evidence: CheckedEvidence) -> NativeResult {
    NativeResult {
        operation_id: test_operation_id(1),
        mode: ModeIdentity {
            tool: "@local//echo:tool".parse().unwrap(),
            mode: "default".parse().unwrap(),
            revision: schema.revision(),
        },
        alias: "echo".parse().unwrap(),
        contract: SuccessContract::of(schema),
        status: ExecutionStatus::Success,
        effects: EffectCertainty::Unknown,
        source_version: None,
        completeness: SourceCompleteness::Incomplete,
        evidence,
    }
}

#[test]
fn inline_null_is_distinct_from_absent_and_malformed_results() {
    let (capture, store) = spiller(SpillPolicy::default());
    let null = schema("null");
    let retain = |value| capture.retain_evidence(&null, &value, EvidenceLimits::default());
    let result = receipt(&null, retain(json!(null)).unwrap());
    let bytes = serde_json::to_vec(&result).unwrap();
    let loaded = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result, loaded);
    assert_eq!(capture.read_evidence(&loaded, &null).unwrap(), json!(null));
    assert!(matches!(
        retain(json!("null")),
        Err(EvidenceError::Contract(_))
    ));
    assert!(matches!(
        capture.read_evidence(&receipt(&null, CheckedEvidence::None), &null),
        Err(EvidenceError::Unavailable)
    ));
    assert!(store.is_empty());
}

#[test]
fn complete_object_checks_length_contract_and_availability() {
    let policy = SpillPolicy::new(test_limits(5, 100));
    let (capture, store) = spiller(policy);
    let string = schema("string");
    let value = json!("αβγ");
    let mut limits = EvidenceLimits {
        inline: ByteSize::new(2),
        retained: ByteSize::new(8),
    };
    let evidence = capture.retain_evidence(&string, &value, limits).unwrap();
    assert!(matches!(evidence, CheckedEvidence::Object { .. }));
    let mut result = receipt(&string, evidence);
    assert_eq!(capture.read_evidence(&result, &string).unwrap(), value);
    assert_eq!(capture.fit_preview("echo", "αβγ"), "αβ");
    assert!(matches!(
        capture.read_evidence(&result, &schema("number")),
        Err(EvidenceError::Mismatch)
    ));
    let (empty, _) = spiller(SpillPolicy::default());
    assert!(matches!(
        empty.read_evidence(&result, &string),
        Err(EvidenceError::Store(ObjectError::NotFound(_)))
    ));
    if let CheckedEvidence::Object { bytes, .. } = &mut result.evidence {
        *bytes = ByteSize::new(7);
    }
    assert!(matches!(
        capture.read_evidence(&result, &string),
        Err(EvidenceError::Mismatch)
    ));
    limits.inline = ByteSize::new(100);
    let large = capture
        .retain_evidence(&string, &json!("αβγδ"), limits)
        .unwrap();
    assert_eq!(
        large,
        CheckedEvidence::OverLimit {
            bytes: ByteSize::new(10),
            limit: limits.retained
        }
    );
    assert_eq!(store.len(), 1);
}
