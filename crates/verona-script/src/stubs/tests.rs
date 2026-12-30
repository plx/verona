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
    let mcp = ToolOrigin::mcp("work".parse().unwrap());
    let extension = ToolOrigin::extension("project".parse().unwrap());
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
    // Recorded by the pre-ToolName registry. A different digest would
    // invalidate existing sessions with this unchanged selection.
    assert_eq!(
        tree.fingerprint().to_string(),
        "757ab3e3b06a2a9a1203ab4da521e55272da87259ecc14b3d59bbcc8e1486aef"
    );
    // The tree is a snapshot: removing the server's tools afterwards leaves it whole.
    for (origin, name) in &sources {
        if *origin == mcp {
            assert!(registry.unregister(origin.qualify(name).as_str()).is_some());
        }
    }
    assert_eq!(
        tree.origins().cloned().collect::<Vec<_>>(),
        [ToolOrigin::Builtin, extension, mcp.clone()]
    );
    assert_eq!(
        tree.names(&mcp).collect::<Vec<_>>(),
        ["read-file", "read_file"]
    );
    assert!(tree.get(&ToolOrigin::Builtin, "read-file").is_none());
    assert_eq!(
        tree.names(&ToolOrigin::mcp("missing".parse().unwrap()))
            .count(),
        0
    );
    let mut functions = BTreeMap::new();
    for (origin, name) in &sources {
        let stub = tree.get(origin, name).unwrap();
        assert!(stub.description.contains("forged"));
        assert!(!stub.declaration.contains("forged"));
        assert_eq!(stub.tool, origin.qualify(name));
        assert_eq!(
            tree.checked_name(&stub.function, &json!({})).unwrap(),
            &stub.tool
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
        concat!(
            "type _array_tool_read[T] = list[T] | tuple[T, ...]\n",
            "async def tool_read(*, limit: None | int = ..., mode: Literal[\"full\", \"summary\"], path: str, samples: _array_tool_read[float] = ...) -> bool: ...\n"
        )
    );
    assert_eq!(
        tree.checked_name("tool_read", &json!({"path":"x","mode":"full"}))
            .unwrap()
            .as_str(),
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
        ToolStubs::from_registry(&registry)
            .unwrap_err()
            .tool
            .as_str(),
        "read"
    );
    let mut invalid_output = ToolRegistry::new();
    invalid_output
        .register(
            ToolOrigin::Builtin,
            Arc::new(Example {
                name: "lookup",
                input: json!({"type":"object"}),
                output: Some(json!({"type":"not_a_type"})),
            }),
        )
        .unwrap();
    assert_eq!(
        ToolStubs::from_registry(&invalid_output)
            .unwrap_err()
            .tool
            .as_str(),
        "lookup"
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
        tree.checked_name("tool_read", &json!({(key):key}))
            .unwrap()
            .as_str(),
        "read"
    );
}

proptest! {
    #[test]
    fn qualified_identifiers_are_valid_and_injective(a in "[A-Za-z0-9_-]{1,128}", b in "[A-Za-z0-9_-]{1,128}") {
        let a = ToolName::new(a);
        let b = ToolName::new(b);
        let id = identifier(&a);
        prop_assert!(id.starts_with("tool"));
        prop_assert!(id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
        prop_assert_eq!(id == identifier(&b), a == b);
    }

    #[test]
    fn nested_arrays_use_one_alias_with_linear_growth(depth in 1_usize..13) {
        let mut item = json!({"type":"string"});
        for _ in 0..depth {
            item = json!({"type":"array","items":item});
        }
        let tree = build(json!({"properties":{"left":item,"right":item}}));
        let source = tree.declarations();
        prop_assert_eq!(source.matches("type _array_tool_read").count(), 1);
        prop_assert_eq!(source.matches("_array_tool_read[").count(), 1 + 2*depth);
        prop_assert!(source.len() < 256 + 40*depth);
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
            "_tool_query_0 = TypedDict(\"_tool_query_0\", {\"page\": NotRequired[int], \"rows\": list[str]}, extra_items=Any)\n",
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
fn object_keywords_do_not_exclude_scalars_without_an_object_type() {
    let fields = json!({"properties":{"name":{"type":"string"}},"required":["name"]});
    for item in [fields.clone(), json!({"allOf":[fields]})] {
        let tree = build(json!({"properties":{"item":item},"required":["item"]}));
        assert!(tree.declarations().contains("item: Any"));
        for value in [
            json!(42),
            json!(null),
            json!(false),
            json!([]),
            json!({"name":"a"}),
        ] {
            assert!(
                tree.checked_name("tool_read", &json!({"item":value}))
                    .is_ok()
            );
        }
        for invalid in [json!({}), json!({"name":42})] {
            assert!(
                tree.checked_name("tool_read", &json!({"item":invalid}))
                    .is_err()
            );
        }
    }
    let tree = build(json!({"properties":{"item":{"allOf":[{"type":"object"}, fields]}}}));
    assert!(tree.declarations().contains(r#"{"name": str}"#));
}

#[test]
fn dictionary_stubs_allow_pattern_keys_and_the_schema_checks_their_names_and_values() {
    let tree = build(json!({
        "type":"object",
        "properties":{"from":{"type":"string"}},
        "required":["from"],
        "patternProperties":{"^tag-":{"type":"integer"}},
        "additionalProperties":false
    }));
    assert!(tree.declarations().contains("extra_items=Any"));
    assert!(
        tree.checked_name("tool_read", &json!({"from":"a","tag-n":5}))
            .is_ok()
    );
    for invalid in [
        json!({"from":"a","other":5}),
        json!({"from":"a","tag-n":"5"}),
    ] {
        assert!(tree.checked_name("tool_read", &invalid).is_err());
    }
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
            ToolOrigin::mcp("docs".parse().unwrap()),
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

#[cfg(feature = "monty")]
mod worker {
    use super::*;
    use crate::{
        HostReply, Limits, Runtime, Step,
        monty::{MontyRuntime, SnapshotKey},
    };
    use std::{env, time::Duration};

    const LIMITS: Limits = Limits {
        memory_bytes: 32 * 1024 * 1024,
        execution_time: Duration::from_secs(5),
        recursion_depth: 100,
        host_calls: 4,
    };

    #[expect(
        clippy::disallowed_methods,
        reason = "VERONA_TEST_MONTY names the pinned worker for these opt-in tests"
    )]
    fn runtime() -> MontyRuntime {
        let path = env::var_os("VERONA_TEST_MONTY").expect("run :stubs_with_worker_test");
        MontyRuntime::new(path, SnapshotKey::new(Box::new([12; 32]))).unwrap()
    }

    fn fixture(minimum: u32) -> ToolStubs {
        let mut registry = ToolRegistry::new();
        let schema = json!({
            "type":"object",
            "properties":{"path":{"type":"string", "minLength":minimum},"lines":{"type":"integer"}},
            "required":["path"],
            "additionalProperties":false
        });
        registry
            .register(ToolOrigin::Builtin, example("read", schema.clone()))
            .unwrap();
        registry
            .register(
                ToolOrigin::mcp("docs".parse().unwrap()),
                example("read-file", schema),
            )
            .unwrap();
        ToolStubs::from_registry(&registry).unwrap()
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn a_late_type_error_prevents_even_the_first_valid_call() {
        let runtime = runtime().with_stubs(fixture(1));
        // The first call would suspend before the bad statement. Checking
        // only when each host call arrives would expose it to the host.
        let first = "await tool_read(path='first')";
        for invalid in [
            "await tool_read(path=123)",
            "await tool_read(lines=4)",
            "await tool_read(path='ok', lines='4')",
            "await tool_read(path=await tool_read(path='answer'))",
        ] {
            let result = runtime.start(&format!("{first}\n{invalid}"), LIMITS);
            let Err(RuntimeError::Script(error)) = result else {
                panic!("expected a preflight diagnostic, got {result:?}")
            };
            assert!(error.contains("tool_read"), "{error}");
        }
        let dynamic = runtime.start("await tool_read(path='')", LIMITS);
        assert!(
            matches!(dynamic, Err(RuntimeError::Script(ref msg)) if msg.contains("path")),
            "{dynamic:?}"
        );
        let unknown = runtime.start("await unlisted()", LIMITS);
        assert!(
            matches!(unknown, Err(RuntimeError::Script(_))),
            "{unknown:?}"
        );
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn typed_gather_exposes_only_the_qualified_calls_in_the_selected_registry() {
        let typed = runtime().with_stubs(fixture(1));
        let code = "import asyncio\nawait asyncio.gather(tool_read(path='a'), tool_read(path='b'))";
        let Step::Suspended(batch) = typed.start(code, LIMITS).unwrap() else {
            panic!("expected a pair of host requests")
        };
        let calls = batch.calls();
        assert_eq!(calls.len(), 2);
        for (call, path) in calls.iter().zip(["a", "b"]) {
            assert_eq!(call.name.as_str(), "read");
            assert_eq!(call.arguments, &json!({"path":path}));
        }
        let Step::Suspended(last) = batch.resume(HostReply::Value(json!(true))).unwrap() else {
            panic!("one reply outstanding")
        };
        let Step::Complete(result) = last.resume(HostReply::Value(json!(false))).unwrap() else {
            panic!("pair complete")
        };
        assert_eq!(result, json!([true, false]));
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn typed_snapshots_require_the_same_schema_and_restore_the_qualified_call() {
        let stubs = fixture(1);
        let remote = stubs
            .get(&ToolOrigin::mcp("docs".parse().unwrap()), "read-file")
            .unwrap();
        let source = format!(
            "ok = await {}(path='doc', lines=5)\nawait tool_read(path='next') if ok else False",
            remote.function
        );
        let typed = runtime().with_stubs(stubs);
        let Step::Suspended(call) = typed.start(&source, LIMITS).unwrap() else {
            panic!("expected host call")
        };
        assert_eq!(call.call().name.as_str(), "mcp__docs__read-file");
        assert_eq!(call.call().arguments, &json!({"path":"doc","lines":5}));
        let snapshot = call.snapshot().unwrap().unwrap();
        drop(call);
        for other in [runtime(), runtime().with_stubs(fixture(2))] {
            assert!(matches!(
                other.restore(&snapshot, LIMITS),
                Err(RuntimeError::InvalidSnapshot)
            ));
        }
        let reopened = runtime()
            .with_stubs(fixture(1))
            .restore(&snapshot, LIMITS)
            .unwrap();
        let Step::Suspended(next) = reopened.resume(HostReply::Value(json!(true))).unwrap() else {
            panic!("second typed host call")
        };
        assert_eq!(next.call().name.as_str(), "read");
        assert!(
            matches!(next.resume(HostReply::Value(json!(true))).unwrap(), Step::Complete(answer) if answer == json!(true))
        );
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn conditional_keywords_do_not_narrow_other_valid_values_before_dispatch() {
        let typed = runtime().with_stubs(build(json!({
            "type":"object",
            "properties":{
                "item":{"properties":{"name":{"type":"string"}},"required":["name"]},
                "row":{"type":"array","prefixItems":[{"type":"string"}],"items":{"type":"integer"}}
            }
        })));
        for (source, expected) in [
            ("item=42", json!({"item":42})),
            ("item=None", json!({"item":null})),
            ("item={'name':'a'}", json!({"item":{"name":"a"}})),
            ("row=['a', 1]", json!({"row":["a",1]})),
            ("row=('a', 1)", json!({"row":["a",1]})),
        ] {
            let Step::Suspended(call) = typed
                .start(&format!("await tool_read({source})"), LIMITS)
                .unwrap()
            else {
                panic!("expected a validated call")
            };
            assert_eq!(call.call().arguments, &expected);
        }
        for bad in [
            "item={}",
            "item={'name':42}",
            "row=[1]",
            "row=['a','b']",
            "row=('a','b')",
        ] {
            let result = typed.start(&format!("await tool_read({bad})"), LIMITS);
            assert!(
                matches!(result, Err(RuntimeError::Script(_))),
                "{bad}: {result:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn typed_array_arguments_accept_tuples_and_lists_at_each_depth() {
        let typed = runtime().with_stubs(build(json!({
            "type":"object",
            "properties":{"matrix":{"type":"array","items":{"type":"array","items":{"type":"number"}}}},
            "required":["matrix"]
        })));
        for source in ["[(1, 2.5), ()]", "((1, 2.5), [])", "[[1, 2.5], []]"] {
            let Step::Suspended(call) = typed
                .start(&format!("await tool_read(matrix={source})"), LIMITS)
                .unwrap()
            else {
                panic!("expected one array call");
            };
            assert_eq!(call.call().arguments, &json!({"matrix":[[1,2.5],[]]}));
        }
        for bad in ["[(1, 'oops')]", "((1, 2.5), 3)", "'not an array'"] {
            let source = format!("await tool_read(matrix=[])\nawait tool_read(matrix={bad})");
            let result = typed.start(&source, LIMITS);
            assert!(
                matches!(result, Err(RuntimeError::Script(_))),
                "{bad}: {result:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn array_results_remain_mutable_lists_even_for_tuple_inputs() {
        let numbers = json!({"type":"array","items":{"type":"integer"}});
        let tool = Example {
            name: "read",
            input: json!({"properties":{"values": numbers},"required":["values"]}),
            output: Some(numbers),
        };
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolOrigin::Builtin, Arc::new(tool))
            .unwrap();
        let typed = runtime().with_stubs(ToolStubs::from_registry(&registry).unwrap());
        let source = "values = await tool_read(values=(1, 2))\nvalues.append(3)\nvalues";
        let Step::Suspended(call) = typed.start(source, LIMITS).unwrap() else {
            panic!("expected an array call");
        };
        assert_eq!(call.call().arguments, &json!({"values":[1,2]}));
        assert!(matches!(
            call.resume(HostReply::Value(json!([1,2]))).unwrap(),
            Step::Complete(result) if result == json!([1,2,3])
        ));
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn open_dictionaries_allow_extra_keys_while_checking_each_known_and_extra_type() {
        for extra in [
            None,
            Some(json!(true)),
            Some(json!({"type":"integer"})),
            Some(json!(false)),
        ] {
            let mut object = json!({
                "type":"object",
                "properties":{"name":{"type":"string"}},
                "required":["name"]
            });
            if let Some(value) = &extra {
                object["additionalProperties"] = value.clone();
            }
            let nested = json!({
                "type":"object","properties":{"item":object},"required":["item"]
            });
            let mut positional = object;
            positional["properties"]["from"] = json!({"type":"string"});
            for (schema, prefix) in [(nested, "item="), (positional, "")] {
                let typed = runtime().with_stubs(build(schema));
                let call = |fields: &str| format!("await tool_read({prefix}{{{fields}}})");
                let first = call("'name':'a'");
                let valid = call("'name':'a','count':3");
                let result = typed.start(&valid, LIMITS);
                if extra == Some(json!(false)) {
                    assert!(matches!(result, Err(RuntimeError::Script(_))), "{result:?}");
                } else {
                    let Step::Suspended(pending) = result.unwrap() else {
                        panic!("expected a tool request")
                    };
                    let args = pending.call().arguments;
                    let item = if prefix.is_empty() {
                        args
                    } else {
                        &args["item"]
                    };
                    assert_eq!(item, &json!({"name":"a","count":3}));
                }
                for invalid in [call("'name':3"), call("'count':3")] {
                    let result = typed.start(&format!("{first}\n{invalid}"), LIMITS);
                    assert!(matches!(result, Err(RuntimeError::Script(_))), "{result:?}");
                }
                let other = call("'name':'a','count':'wrong type for int'");
                let result = typed.start(&format!("{first}\n{other}"), LIMITS);
                if matches!(extra, Some(Value::Object(_) | Value::Bool(false))) {
                    assert!(matches!(result, Err(RuntimeError::Script(_))), "{result:?}");
                } else {
                    assert!(matches!(result, Ok(Step::Suspended(_))), "{result:?}");
                }
            }
        }
    }

    #[test]
    #[ignore = "requires the pinned Monty worker"]
    fn a_dictionary_preserves_non_keyword_fields_and_checks_nested_types() {
        let schema = json!({
            "type":"object",
            "properties":{
                "from":{"type":"object", "properties":{"text":{"type":"string"}},"required":["text"]},
                "file-mode":{"enum":["read","write"]}
            },
            "required":["from","file-mode"]
        });
        let typed = runtime().with_stubs(build(schema));
        let valid = "await tool_read({'from':{'text':'example'},'file-mode':'read'})";
        let Step::Suspended(pending) = typed.start(valid, LIMITS).unwrap() else {
            panic!("typed dictionary")
        };
        assert_eq!(
            pending.call().arguments,
            &json!({"from":{"text":"example"},"file-mode":"read"})
        );
        let bad = valid.replace("'example'", "123");
        let result = typed.start(&format!("{valid}\n{bad}"), LIMITS);
        assert!(matches!(result, Err(RuntimeError::Script(_))), "{result:?}");
    }
}
