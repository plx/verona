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
        .register(
            ToolOrigin::extension("demo".parse().unwrap()),
            Arc::<Echo>::clone(&implementation),
        )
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

/// A tool with another description for Claude models.
struct Described(&'static str);

#[async_trait]
impl Tool for Described {
    fn name(&self) -> &'static str {
        self.0
    }
    fn description(&self) -> &'static str {
        "Any model"
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    fn variants(&self) -> BTreeMap<ModelFamily, ToolVariant> {
        let variant = ToolVariant {
            description: "Claude".into(),
            input_schema: self.input_schema(),
        };
        [("claude".parse().unwrap(), variant)].into()
    }
    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text("Done."))
    }
}

#[test]
fn offering_other_edit_tools_gives_the_request_of_a_policy_that_selects_them() {
    let mut registry = ToolRegistry::new();
    for name in ["read", "edit", "multi_edit", "apply_patch", "write"] {
        registry
            .register(ToolOrigin::Builtin, Arc::new(Described(name)))
            .unwrap();
    }
    let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry);
    let model = ModelId::new("claude-opus-5-5");
    let mut selecting = |style| {
        preamble.set_editing(Some(EditPolicy {
            default: Some(style),
            ..EditPolicy::default()
        }));
        let mut request = CanonicalRequest::new(model.clone());
        let edit_style = preamble.edit_style(&model);
        let mut tool_variants;
        (request.preamble, tool_variants) = preamble.for_model(&model, edit_style);
        // A loaded tool is not in the preamble, but its variant is recorded.
        tool_variants.insert("mcp__demo__echo".into(), None);
        BuiltRequest {
            request,
            tool_variants,
            edit_style,
            item_entries: Vec::new(),
            included_source_refs: Vec::new(),
            resume_points: Vec::new(),
        }
    };
    let exact = selecting(EditStyle::ExactReplace);
    let patch = selecting(EditStyle::Patch);
    assert_ne!(exact, patch);
    for (from, to) in [(&exact, &patch), (&patch, &exact)] {
        let mut built = from.clone();
        preamble.offer_edit_tools(&mut built, to.edit_style.unwrap());
        assert_eq!(&built, to);
    }
}
