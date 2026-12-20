//! Approved Verona values as received by the first tracing observer (#1061).

use super::REDACTED;
use super::observer::Datum::U64;
use super::{BTreeMap, Context, Text, observed, render, vl};
use verona_log::Numeric;
use verona_types::{
    BaselineTokens, BilledTokens, BlockIndex, ByteSize, Millis, ModelId, PermissionMode,
    ProviderId, ReasoningEffort, Secs, SummaryPartIndex,
};

#[test]
fn counts_keep_their_declared_unit_and_native_width() {
    // Tracing widens unsigned fields. Check the widths used by numeric
    // message slots independently of the field visitor.
    fn count(_: &impl Numeric<Primitive = u64>) {}
    fn index(_: &impl Numeric<Primitive = u32>) {}

    let baseline_tokens = BaselineTokens::new(17);
    let billed_tokens = BilledTokens::new(u64::MAX);
    let bytes = ByteSize::from_mib(1);
    let timeout_ms = Millis::<1, 60_000>::new(4_000).unwrap();
    let ttl_secs = Secs::<1>::new(4).unwrap();
    let block = BlockIndex::new(u32::MAX);
    let part = SummaryPartIndex::new(2);

    count(&baseline_tokens);
    count(&billed_tokens);
    count(&bytes);
    count(&timeout_ms);
    count(&ttl_secs);
    index(&block);
    index(&part);

    let observed = observed(|| {
        vl::info!("{estimate:04} tokens, {size:#x} bytes", estimate = baseline_tokens,
            size = bytes; baseline_tokens, billed_tokens, bytes, timeout_ms, ttl_secs, block, part,
            hidden = sensitive!(billed_tokens));
    });
    assert_eq!(
        observed,
        BTreeMap::from([
            ("message", Text("0017 tokens, 0x100000 bytes".into())),
            ("baseline_tokens", U64(17)),
            ("billed_tokens", U64(u64::MAX)),
            ("bytes", U64(1_048_576)),
            ("timeout_ms", U64(4_000)),
            ("ttl_secs", U64(4)),
            ("block", U64(u64::from(u32::MAX))),
            ("part", U64(2)),
            ("hidden", Text(REDACTED.into())),
        ])
    );
}

#[test]
fn closed_kinds_have_fixed_spellings_and_opaque_names_stay_private() {
    let strict = Context::strict();
    assert_eq!(
        render(&strict, &PermissionMode::ALL),
        "[plan, default, accept-edits, bypass]"
    );
    assert_eq!(
        render(&strict, &ReasoningEffort::ALL),
        "[none, minimal, low, medium, high, xhigh, max]"
    );
    let provider = ProviderId::new(ProviderId::ANTHROPIC);
    let model = ModelId::new("configured\nmodel");
    let observed = observed(|| {
        vl::info!("selected"; provider, model, mode = PermissionMode::AcceptEdits,
            effort = ReasoningEffort::Xhigh);
    });
    assert_eq!(
        observed,
        BTreeMap::from([
            ("message", Text("selected".into())),
            ("provider", Text(REDACTED.into())),
            ("model", Text(REDACTED.into())),
            ("mode", Text("accept-edits".into())),
            ("effort", Text("xhigh".into())),
        ])
    );
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    {
        let dev = vl::TestContext::development();
        assert_eq!(render(&dev, &provider), "anthropic");
        assert_eq!(render(&dev, &model), "configured\\nmodel");
    }
}

#[test]
fn sequences_of_newtypes_keep_each_element_policy() {
    let strict = Context::strict();
    let sizes = [ByteSize::from_kib(1), ByteSize::new(2)];
    assert_eq!(render(&strict, &sizes), "[1024, 2]");
    assert_eq!(render(&strict, &[1_u8, 2]), REDACTED);
    let providers = [
        ProviderId::new("custom"),
        ProviderId::new(ProviderId::OPENAI),
    ];
    assert_eq!(
        render(&strict, &providers),
        format!("[{REDACTED}, {REDACTED}]")
    );
}

#[cfg(feature = "model-ids")]
#[test]
fn local_trace_ids_keep_the_canonical_model_spelling() {
    use verona_model::id::{AttemptId, InvocationId, OperationId, ScopeId, SessionId};

    let session_id: SessionId = "ses_019b0a1c2d3e7f40800000000000abcd".parse().unwrap();
    let uuid = session_id.as_uuid();
    let attempt_id = AttemptId::from_uuid(uuid);
    let scope_id = ScopeId::from_uuid(uuid);
    let invocation_id = InvocationId::from_uuid(uuid);
    let operation_id = OperationId::from_uuid(uuid);
    let observed = observed(|| {
        vl::info!("trace"; session_id, attempt_id, scope_id, invocation_id, operation_id,
            masked = sensitive!(session_id));
    });
    for (key, prefix) in [
        ("session_id", "ses"),
        ("attempt_id", "att"),
        ("scope_id", "scp"),
        ("invocation_id", "inv"),
        ("operation_id", "opn"),
    ] {
        assert_eq!(
            observed[key],
            Text(format!("{prefix}_019b0a1c2d3e7f40800000000000abcd"))
        );
    }
    assert_eq!(observed["masked"], Text(REDACTED.into()));
}
