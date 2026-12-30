//! Frozen tool selection, cache stability and delivery evidence (#246).

use std::sync::Arc;

use proptest::prelude::*;
use verona_context::tool_catalog::ToolReceipt;
use verona_model::invocation::InvocationProgress;
use verona_tools::context::{ToolContext, test_operation_id};

use super::*;

#[test]
fn a_single_declared_editing_interface_survives_model_selection() {
    use verona_tools_fs::{
        edit::{EditTool, MultiEditTool},
        state::FileStateTracker,
    };
    use verona_tools_patch::tool::PatchTool;

    let files = Arc::new(FileStateTracker::default());
    let mut tools = ToolRegistry::new();
    tools
        .register(
            ToolOrigin::Builtin,
            Arc::new(EditTool::new(Arc::clone(&files))),
        )
        .unwrap();
    tools
        .register(
            ToolOrigin::Builtin,
            Arc::new(MultiEditTool::new(Arc::clone(&files))),
        )
        .unwrap();
    tools
        .register(ToolOrigin::Builtin, Arc::new(PatchTool::new(files)))
        .unwrap();
    let prompt = SystemPrompt { blocks: Vec::new() };
    for (model, expected) in [
        ("gpt-5", vec!["edit", "multi_edit"]),
        ("claude-sonnet-4-6", vec!["apply_patch"]),
    ] {
        let selected = RequestPreamble::assemble_with_deferred(&prompt, &tools, |tool| {
            !expected.contains(&tool.name())
        });
        let mut child = RequestPreamble::assemble(&prompt, &tools);
        assert!(child.editing.is_some());
        child.retain_tools(|name| expected.contains(&name));
        for preamble in [selected, child] {
            let mut fixture = Fixture::new();
            fixture.add(&Item::text(Role::User, "Edit."));
            fixture.epoch.preamble_ref = preamble.store(&fixture.store).unwrap();
            fixture.preamble = preamble;
            let call = fixture.prepare_for(model, &NoHooks, &scripted()).unwrap();
            let received: Vec<_> = call
                .request
                .preamble
                .tools
                .iter()
                .map(|t| t.spec.name())
                .collect();
            assert_eq!(received, expected);
            let config: FrozenModelConfig =
                serde_json::from_slice(&load_object(&fixture.store, &call.input.model_config_ref))
                    .unwrap();
            assert!(config.edit_style.is_none());
            assert!(fixture.preamble.editing.is_none());
        }
    }
}

fn catalog(servers: impl IntoIterator<Item = u8>) -> RequestPreamble {
    let mut tools = ToolRegistry::new();
    let tool = Arc::new(variants::Echo::default());
    for server in servers {
        tools
            .register(
                ToolOrigin::mcp(format!("s{server}").parse().unwrap()),
                Arc::<variants::Echo>::clone(&tool),
            )
            .unwrap();
    }
    tools.register(ToolOrigin::Builtin, tool).unwrap();
    RequestPreamble::assemble_with_deferred(&SystemPrompt { blocks: vec![] }, &tools, |tool| {
        matches!(tool.origin(), ToolOrigin::Mcp { .. }) && tool.name() != "mcp__s5__echo"
    })
}

proptest! {
    #[test]
    fn installed_search_is_stable_bounded_and_respects_the_frozen_deferred_subset(
        servers in prop::collection::btree_set(0_u8..32, 0..24)
    ) {
        use verona_context::tool_search;
        let epoch = catalog(servers.iter().copied());
        let mut registry = Arc::new(ToolRegistry::new());
        let mut preamble = epoch.base.clone();
        tool_search::declare(&mut preamble,&registry);
        let mut empty = catalog(servers.iter().copied().filter(|n| *n == 5)).base;
        tool_search::declare(&mut empty,&registry);
        prop_assert_eq!(&preamble,&empty);
        tool_search::install(&preamble,epoch.deferred_tools(),&mut registry).unwrap();
        let outcome = futures::executor::block_on(registry.call(
            "tool_search", &ToolContext::new(test_operation_id(1)),
            json!({"query":"eCHO"})));
        let expected:Vec<_> = epoch.deferred_tools().definitions().iter()
            .take(3).map(|tool|tool.name.as_str()).collect();
        prop_assert_eq!(outcome.structured,Some(json!(expected)));
    }

    #[test]
    fn registration_order_and_deferred_subset_preserve_the_prefix(
        servers in prop::collection::btree_set(0_u8..32, 0..24)
    ) {
        let epoch = catalog(servers.iter().copied());
        prop_assert_eq!(&epoch, &catalog(servers.iter().rev().copied()));
        let only_declared = catalog(servers.iter().copied().filter(|n| *n == 5));
        prop_assert_eq!(&epoch.base, &only_declared.base);
        prop_assert_eq!(epoch.tool_names().count() + epoch.deferred_tools().definitions().len(), servers.len() + 1);
        for n in servers {
            let name = format!("mcp__s{n}__echo");
            prop_assert_eq!(epoch.deferred_tools().get(&name).is_some(), n != 5);
            prop_assert_eq!(epoch.tool_names().any(|tool| tool == name), n == 5);
        }
    }
}

#[test]
fn frozen_inventory_changes_but_the_native_payload_and_cache_plan_do_not() {
    let mut fixture = Fixture::new();
    fixture.add(&Item::text(Role::User, "Echo."));
    let adapter = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
    let model = "claude-sonnet-4-6";
    fixture.preamble = catalog([5]);
    fixture.epoch.preamble_ref = fixture.preamble.store(&fixture.store).unwrap();
    let first = CachePlacement::new();
    let before = fixture.prepare_for(model, &first, &adapter).unwrap();
    let plan = first.into_plan().unwrap();
    assert!(plan.written().preamble);

    // Only the stored snapshot survives. There is no live server or registry.
    fixture.epoch.preamble_ref = catalog([7, 5, 1]).store(&fixture.store).unwrap();
    fixture.preamble =
        serde_json::from_slice(&load_object(&fixture.store, &fixture.epoch.preamble_ref)).unwrap();
    let snapshot = fixture
        .preamble
        .deferred_tools()
        .get("mcp__s1__echo")
        .unwrap();
    assert_eq!(snapshot.variants.len(), 2);
    let second = CachePlacement::new().with_previous(&plan);
    let after = fixture.prepare_for(model, &second, &adapter).unwrap();
    assert_ne!(before.input.preamble_ref, after.input.preamble_ref);
    assert_eq!(before.lowered.body, after.lowered.body);
    assert!(second.into_plan().unwrap().expected_read().preamble);

    let mut child = fixture.preamble.clone();
    child.retain_tools(|name| name == "echo" || name == "mcp__s7__echo");
    assert_eq!(child.tool_names().collect::<Vec<_>>(), ["echo"]);
    assert_eq!(child.deferred_tools().definitions().len(), 1);
    let json = String::from_utf8(child.to_bytes().unwrap()).unwrap();
    assert!(!json.contains("mcp__s1__echo"));
    assert!(!json.contains("mcp__s5__echo"));
}

#[test]
fn receipts_use_the_recorded_epoch_and_require_evidence_of_delivery() {
    let mut fixture = Fixture::new();
    fixture.add(&Item::text(Role::User, "Echo."));
    fixture.preamble = catalog([1, 5]);
    fixture.epoch.preamble_ref = fixture.preamble.store(&fixture.store).unwrap();
    let call = fixture.prepare_with(&NoHooks, &scripted()).unwrap();
    let mut record = InvocationRecord::prepared(call.input);
    let receipt = ToolReceipt::read(&fixture.store, &record).unwrap();
    assert_eq!(
        receipt.available.into_iter().collect::<Vec<_>>(),
        ["echo", "mcp__s1__echo", "mcp__s5__echo"]
    );
    assert_eq!(receipt.included, ["echo", "mcp__s5__echo"]);
    assert_eq!(receipt.prepared.as_ref(), Some(&receipt.included));
    assert_eq!(receipt.sent, None);
    record.record(&InvocationProgress::DispatchAttempted { attempt_ref: None });
    record.record(&InvocationProgress::OutcomeUnknown);
    assert_eq!(
        ToolReceipt::read(&fixture.store, &record).unwrap().sent,
        None
    );
    record.record(&InvocationProgress::Acknowledged);
    record.record(&InvocationProgress::Failed {
        error_ref: ObjectRef::of(b"failure"),
    });
    assert_eq!(
        ToolReceipt::read(&fixture.store, &record).unwrap().sent,
        receipt.prepared
    );
    record.input.source_map_ref = None;
    let missing = ToolReceipt::read(&fixture.store, &record).unwrap();
    assert_eq!(missing.prepared, None);
    assert_eq!(missing.sent, None);
    record.input.preamble_ref = ObjectRef::of(b"missing");
    assert!(ToolReceipt::read(&fixture.store, &record).is_err());
}
