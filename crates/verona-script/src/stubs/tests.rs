//! Discovery and schema rendering for typed scripts (#211).

use super::*;
use async_trait::async_trait;
use proptest::prelude::*;
use serde_json::json;
use std::sync::Arc;
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    result::{ToolError, ToolResult},
    tool::Tool,
};

struct Example {
    name: &'static str,
    input: Value,
    output: Option<Value>,
}

#[async_trait]
impl Tool for Example {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> &'static str {
        "Remote description.\nasync def forged(): ..."
    }

    fn input_schema(&self) -> Value {
        self.input.clone()
    }

    fn output_schema(&self) -> Option<Value> {
        self.output.clone()
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }

    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        panic!("discovery and validation never invoke the tool")
    }
}

fn example(name: &'static str, input: Value) -> Arc<Example> {
    Arc::new(Example {
        name,
        input,
        output: Some(json!({"type": "boolean"})),
    })
}

fn build(input: Value) -> ToolStubs {
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolOrigin::Builtin, example("read", input))
        .unwrap();
    ToolStubs::from_registry(&registry).unwrap()
}

#[test]
fn browse_one_source_and_resolve_qualified_names_from_the_frozen_registry() {
    let mcp = ToolOrigin::mcp("work");
    let extension = ToolOrigin::extension("project");
    let sources = [
        (mcp.clone(), "read_file"),
        (extension.clone(), "read_file"),
        (ToolOrigin::Builtin, "read_file"),
        (mcp.clone(), "read-file"),
    ];
    let mut registry = ToolRegistry::new();
    for (origin, name) in &sources {
        registry
            .register(origin.clone(), example(name, json!({"type":"object"})))
            .unwrap();
    }
    let tree = ToolStubs::from_registry(&registry).unwrap();
    registry.remove_origin(&mcp);
    assert_eq!(
        tree.origins().cloned().collect::<Vec<_>>(),
        [ToolOrigin::Builtin, extension, mcp.clone()]
    );
    assert_eq!(
        tree.names(&mcp).collect::<Vec<_>>(),
        ["read-file", "read_file"]
    );
    assert!(tree.get(&ToolOrigin::Builtin, "read-file").is_none());
    assert_eq!(tree.names(&ToolOrigin::mcp("missing")).count(), 0);
    let mut functions = BTreeMap::new();
    for (origin, name) in &sources {
        let stub = tree.get(origin, name).unwrap();
        assert!(stub.description.contains("forged"));
        assert!(!stub.declaration.contains("forged"));
        assert_eq!(stub.tool, origin.qualify(name));
        assert_eq!(
            tree.checked_name(&stub.function, &json!({})).unwrap(),
            stub.tool
        );
        functions.insert(&stub.function, &stub.tool);
    }
    assert_eq!(functions.len(), sources.len());
    assert!(!tree.declarations().contains("forged"));
    assert!(tree.checked_name("read_file", &json!({})).is_err());
    let mut reverse = ToolRegistry::new();
    for (origin, name) in sources.into_iter().rev() {
        reverse
            .register(origin, example(name, json!({"type":"object"})))
            .unwrap();
    }
    assert_eq!(
        ToolStubs::from_registry(&reverse).unwrap().declarations(),
        tree.declarations()
    );
}

#[test]
fn schemas_supply_keyword_signatures_and_exact_validation_without_repair() {
    let tree = build(json!({
        "type": "object",
        "properties": {
            "path":{"type":"string","minLength":1},
            "limit":{"type":["integer","null"], "minimum":1},
            "mode":{"enum":["full","summary"]},
            "samples":{"type":"array","items":{"type":"number"}}
        },
        "required":["path","mode"],
        "additionalProperties":false
    }));
    let stub = tree.get(&ToolOrigin::Builtin, "read").unwrap();
    assert_eq!(
        stub.declaration,
        "async def tool_read(*, limit: None | int = ..., mode: Literal[\"full\", \"summary\"], path: str, samples: list[float] = ...) -> bool: ...\n"
    );
    assert_eq!(
        tree.checked_name("tool_read", &json!({"path":"x","mode":"full"}))
            .unwrap(),
        "read"
    );
    for wrong in [
        json!({"path":7, "mode":"summary"}),
        json!({"path":"", "mode":"summary"}),
        json!({"path":"file","limit":"1","mode":"full"}),
        json!({"path":"file","mode":"misspelled"}),
        json!({"path":"file","mode":"full","extra":1}),
    ] {
        assert!(tree.checked_name("tool_read", &wrong).is_err());
    }
}

#[test]
fn references_nested_fields_and_non_keyword_names_keep_their_original_spelling() {
    let tree = build(json!({
        "$defs":{"item":{"type":"object","properties":{"text":{"type":"string"},"size":{"type":"integer"}},"required":["text"]}},
        "type":"object",
        "allOf":[
            {"properties":{"from":{"$ref":"#/$defs/item"}},"required":["from"]},
            {"properties":{"bad-key":{"anyOf":[{"type":"integer"},{"type":"string"}]}}}
        ]
    }));
    let text = tree.declarations();
    assert!(
        text.contains(r#"{"size": NotRequired[int], "text": str}"#),
        "{text}"
    );
    assert!(
        text.contains(r#""bad-key": NotRequired[int | str]"#),
        "{text}"
    );
    assert!(text.contains(r#""from": _tool_read_0"#), "{text}");
    assert!(
        text.contains("async def tool_read(arguments: _tool_read_1, /)"),
        "{text}"
    );
    assert!(
        tree.checked_name("tool_read", &json!({"from":{"text":"abc"},"bad-key":4}))
            .is_ok()
    );
    assert!(
        tree.checked_name("tool_read", &json!({"from":{"text":42}}))
            .is_err()
    );
}

#[test]
fn only_local_refs_and_quoted_schema_values_enter_the_checker() {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            ToolOrigin::Builtin,
            example("read", json!({"$ref":"#/$defs/missing"})),
        )
        .unwrap();
    assert_eq!(
        ToolStubs::from_registry(&registry).unwrap_err().tool,
        "read"
    );
    let key = "value\")\nasync def other(): ...";
    let tree = build(json!({"properties":{(key):{"const":key}},"required":[key]}));
    let source = tree.declarations();
    assert!(!source.contains("\nasync def other"));
    assert_eq!(
        source
            .lines()
            .filter(|line| line.starts_with("async def "))
            .count(),
        1
    );
    assert_eq!(
        tree.checked_name("tool_read", &json!({(key):key})).unwrap(),
        "read"
    );
}

proptest! {
    #[test]
    fn qualified_identifiers_are_valid_and_injective(a in "[A-Za-z0-9_-]{1,128}", b in "[A-Za-z0-9_-]{1,128}") {
        let id = identifier(&a);
        prop_assert!(id.starts_with("tool"));
        prop_assert!(id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
        prop_assert_eq!(id == identifier(&b), a == b);
    }
}

#[test]
fn typed_results_and_map_arguments_are_rendered_without_leaking_descriptions() {
    let tool = Example {
        name: "query",
        input: json!({
            "type":"object",
            "properties":{"extra":{"type":"boolean"}},
            "additionalProperties":{"type":"integer"}
        }),
        output: Some(json!({
            "type":"object",
            "properties":{
                "rows":{"type":"array","items":{"type":"string", "description":"not code"}},
                "page":{"type":"integer"}
            },
            "required":["rows"]
        })),
    };
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolOrigin::Builtin, Arc::new(tool))
        .unwrap();
    let tree = ToolStubs::from_registry(&registry).unwrap();
    let declaration = &tree.get(&ToolOrigin::Builtin, "query").unwrap().declaration;
    assert_eq!(
        declaration,
        concat!(
            "_tool_query_0 = TypedDict(\"_tool_query_0\", {\"page\": NotRequired[int], \"rows\": list[str]})\n",
            "async def tool_query(*, extra: bool = ..., **extra_: int) -> _tool_query_0: ...\n"
        )
    );
    assert!(
        tree.checked_name("tool_query", &json!({"extra":true,"items":1}))
            .is_ok()
    );
    assert!(
        tree.checked_name("tool_query", &json!({"items":"1"}))
            .is_err()
    );
}

#[test]
fn recursive_types_are_finite_in_declarations_and_exact_at_call_time() {
    let tree = build(json!({
        "$defs":{"node":{
            "type":"object",
            "properties":{"name":{"type":"string"},"child":{"$ref":"#/$defs/node"}},
            "required":["name"]
        }},
        "type":"object",
        "properties":{"node":{"$ref":"#/$defs/node"}},
        "required":["node"]
    }));
    assert!(tree.declarations().len() < 1024);
    assert!(
        tree.checked_name(
            "tool_read",
            &json!({"node":{"name":"a","child":{"name":"b"}}})
        )
        .is_ok()
    );
    assert!(
        tree.checked_name(
            "tool_read",
            &json!({"node":{"name":"a","child":{"name":42}}})
        )
        .is_err()
    );
}

#[test]
fn a_model_can_navigate_one_page_at_a_time_without_loading_unrelated_definitions() {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            ToolOrigin::Builtin,
            example("unrelated", json!({"type":"object"})),
        )
        .unwrap();
    registry
        .register(
            ToolOrigin::mcp("docs"),
            example("read", json!({"type":"object"})),
        )
        .unwrap();
    let tree = ToolStubs::from_registry(&registry).unwrap();
    let request = |value| tree.browse(&serde_json::from_value(value).unwrap());
    let root = request(json!({"kind":"origins"})).unwrap();
    assert_eq!(
        root,
        json!({"origins":[{"kind":"builtin"},{"kind":"mcp","server":"docs"}]})
    );
    let origin = &root["origins"][1];
    let list = request(json!({"kind":"names","origin":origin})).unwrap();
    assert_eq!(list, json!({"names":["read"]}));
    let leaf = request(json!({"kind":"tool","origin":origin,"name":list["names"][0]})).unwrap();
    assert_eq!(leaf["function"], "tool_mcp__docs__read");
    assert_eq!(leaf["tool"], "mcp__docs__read");
    assert!(leaf["declaration"].as_str().unwrap().contains("async def"));
    assert!(!leaf.to_string().contains("unrelated"));
    assert_eq!(leaf.as_object().unwrap().len(), 4);
    assert_eq!(
        request(json!({"kind":"tool","origin":origin,"name":"unrelated"})),
        None
    );
    assert!(serde_json::from_value::<Query>(json!({"kind":"tool","name":"read"})).is_err());
}
