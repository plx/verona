//! Check the pair as seen by a trace subscriber and a strict exporter (#1061).

use super::REDACTED;
use verona_log::ModelLabels;
use verona_types::{ModelId, ProviderId};

use super::{Context, Text, observed, render, vl};

#[test]
fn reviewed_fields_are_public_but_the_original_ids_are_private() {
    for (provider, model) in [
        (ProviderId::ANTHROPIC, "claude-opus-5-5"),
        (ProviderId::ANTHROPIC, "claude-opus-5-6"),
        (ProviderId::ANTHROPIC, "claude-sonnet-5-6"),
        (ProviderId::GOOGLE, "gemini-4-carbon"),
        (ProviderId::OPENAI, "gpt-6.2-astra"),
    ] {
        let raw_provider = ProviderId::new(provider);
        let raw_model = ModelId::new(model);
        let labels = ModelLabels::new(&raw_provider, &raw_model);
        let fields = observed(|| {
            vl::info!("choice"; raw_provider, raw_model,
                provider = labels.provider(), model = labels.model(),
                hidden = sensitive!(labels.model()));
        });
        assert_eq!(fields["raw_provider"], Text(REDACTED.into()));
        assert_eq!(fields["raw_model"], Text(REDACTED.into()));
        assert_eq!(fields["provider"], Text(provider.into()));
        assert_eq!(fields["model"], Text(model.into()));
        assert_eq!(fields["hidden"], Text(REDACTED.into()));
    }
}

#[test]
fn a_user_label_cannot_gain_approval_from_its_shape_or_another_provider() {
    let long = "a".repeat(1 << 20);
    let strict = Context::strict();
    let unknown = ModelLabels::UNKNOWN;
    assert_eq!(unknown.provider().as_str(), "unknown");
    assert_eq!(unknown.model().as_str(), "unknown");
    for (provider, model, expected_provider) in [
        ("", "", "unknown"),
        ("lab", "company/demo:tag", "unknown"),
        ("scripted", "scripted", "unknown"),
        ("lab", "claude-opus-5-5", "unknown"),
        ("Anthropic", "claude-opus-5-5", "unknown"),
        ("anthropic\n", "claude-opus-5-5", "unknown"),
        (long.as_str(), "claude-opus-5-5", "unknown"),
        ("anthropic", "gpt-6.2-astra", "anthropic"),
        ("anthropic", "claude-fixture-9", "anthropic"),
        ("anthropic", "claude-opus-5-5 ", "anthropic"),
        ("anthropic", "claude-opus-5-5\n", "anthropic"),
        ("anthropic", "claude-opus-5-5-sentinel", "anthropic"),
        ("anthropic", "claude-opus-5-５", "anthropic"),
        ("anthropic", "anthropic/claude-opus-5-5", "anthropic"),
        ("anthropic", "", "anthropic"),
        ("anthropic", &long, "anthropic"),
    ] {
        let labels = ModelLabels::new(&ProviderId::new(provider), &ModelId::new(model));
        assert_eq!(labels.provider().as_str(), expected_provider);
        assert_eq!(labels.model().as_str(), "unknown");
        assert_eq!(render(&strict, &labels.provider()), expected_provider);
        assert_eq!(render(&strict, &labels.model()), "unknown");
        assert!(!format!("{labels:?}").contains("sentinel"));
        let fields = observed(|| {
            vl::info!("choice"; provider = labels.provider(), model = labels.model());
        });
        assert_eq!(fields["provider"], Text(expected_provider.into()));
        assert_eq!(fields["model"], Text("unknown".into()));
        #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
        {
            let dev = vl::TestContext::development();
            assert_eq!(render(&dev, &labels.provider()), expected_provider);
            assert_eq!(render(&dev, &labels.model()), "unknown");
        }
    }
}
