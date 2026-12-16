//! Per-family schemas on native provider requests and invocation receipts (#173).

use super::*;
use async_trait::async_trait;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use verona_tools::{
    context::{ToolContext, test_operation_id},
    meta::ToolMeta,
    registry::ToolOrigin,
    result::{ToolError, ToolResult},
    tool::Tool,
};

#[derive(Default)]
pub(super) struct Echo(AtomicUsize);

#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }
    fn description(&self) -> &'static str {
        "Echo any message"
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    fn variants(&self) -> BTreeMap<ModelFamily, ToolVariant> {
        [("claude","message"), ("gpt","text")].into_iter().map(|(family, field)| {
            (family.parse().unwrap(), ToolVariant {
                description: format!("Echo the {field} argument"),
                input_schema: json!({"type":"object","properties":{(field):{"type":"string"}},
                    "required":[field],"additionalProperties":false}),
            })
        }).collect()
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::text(
            args["message"]
                .as_str()
                .or_else(|| args["text"].as_str())
                .unwrap()
                .to_owned(),
        ))
    }
}

#[tokio::test]
async fn native_requests_share_one_tool_and_record_the_actual_variant() {
    let implementation = Arc::new(Echo::default());
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolOrigin::extension("demo"), implementation.clone())
        .unwrap();
    let mut fixture = Fixture::new();
    fixture.add(&Item::user(vec![ContentBlock::text("echo")]));
    let epoch = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry);
    fixture.epoch.preamble_ref = epoch.store(&fixture.store).unwrap();
    // Simulate reopening with different live catalogue data.
    fixture.preamble =
        serde_json::from_slice(&load_object(&fixture.store, &fixture.epoch.preamble_ref)).unwrap();
    let openai = verona_provider_openai::client::OpenAiClient::new().unwrap();
    let anthropic = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
    let cases: [(&dyn ProviderAdapter, &str, &str, &str, &str); 2] = [
        (
            &anthropic,
            "claude-sonnet-4-6",
            "claude",
            "input_schema",
            "message",
        ),
        (&openai, "gpt-5", "gpt", "parameters", "text"),
    ];
    for (adapter, model, family, schema, field) in cases {
        let call = fixture.prepare_for(model, &NoHooks, adapter).unwrap();
        let bytes = load_object(&fixture.store, &call.input.request_ref);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let tool = &body["tools"][0];
        assert_eq!(tool["name"], "demo__echo");
        assert_eq!(tool["description"], format!("Echo the {field} argument"));
        assert_eq!(tool[schema]["required"], json!([field]));
        let frozen: FrozenModelConfig =
            serde_json::from_slice(&load_object(&fixture.store, &call.input.model_config_ref))
                .unwrap();
        assert_eq!(
            frozen.tool_variants["demo__echo"]
                .as_ref()
                .unwrap()
                .as_str(),
            family
        );
        assert_eq!(call.input.preamble_ref, epoch.object_ref().unwrap());
        let result = registry
            .call(
                "demo__echo",
                &ToolContext::new(test_operation_id(1)),
                json!({(field):"hello"}),
            )
            .await;
        assert_eq!(result.joined_text(), "hello");
    }
    assert_eq!(implementation.0.load(Ordering::Relaxed), 2);
    let call = fixture
        .prepare_for("custom-model", &NoHooks, &scripted())
        .unwrap();
    let config: FrozenModelConfig =
        serde_json::from_slice(&load_object(&fixture.store, &call.input.model_config_ref)).unwrap();
    assert_eq!(config.tool_variants.get("demo__echo"), Some(&None));
    assert_eq!(call.request.preamble, epoch.base);
}

#[test]
fn legacy_epoch_bytes_and_hash_are_stable_without_variants() {
    let fixture = Fixture::new();
    let original = serde_json::to_vec(&fixture.preamble.base).unwrap();
    let loaded: RequestPreamble = serde_json::from_slice(&original).unwrap();
    assert_eq!(loaded.to_bytes().unwrap(), original);
    assert_eq!(loaded.object_ref().unwrap(), ObjectRef::of(&original));
    assert!(!loaded.label_tool_results);
    assert!(fixture.preamble.label_tool_results);
}
