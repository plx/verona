//! Freeze an exact native input independently from the provider projection (#1582).

use super::*;
use verona_tools::schema::{NativeProjectionError, SchemaSubset};
use verona_tools::validate::{NativeSchema, SchemaBoundary, SchemaCache};
use verona_types::Blake3Digest;

fn contract(minimum: u64) -> NativeSchema {
    let document = json!({
        "type":"object", "additionalProperties":false,
        "properties":{"before":{"$ref":"#/$defs/count"}}, "required":["before"],
        "$defs":{
            "count":{"type":"integer","minimum": minimum},
            "output":{"type":"string","description":"private output contract"}
        }
    });
    let bytes = serde_json::to_vec(&document).unwrap();
    SchemaCache::new()
        .native(
            &"@builtin//read:input".parse().unwrap(),
            Blake3Digest::of(&bytes),
            SchemaBoundary::Arguments,
            &bytes,
        )
        .unwrap()
}

fn preamble(input: &NativeSchema) -> RequestPreamble {
    let mut preamble = RequestPreamble::default();
    preamble.base.tools.push(ToolDefinition::function(
        PreambleSource::Tool("reader"),
        "reader",
        "Read lines.",
        input.canonical().clone(),
    ));
    preamble
}

#[test]
fn a_projection_cannot_remove_a_required_input_or_replace_a_different_definition() {
    let input = contract(1);
    assert!(matches!(
        preamble(&input).with_native_input(
            "reader",
            &input,
            &SchemaSubset::new("narrow", ["required"])
        ),
        Err(NativeInputError::Projection(
            NativeProjectionError::Structure
        ))
    ));
    assert!(matches!(
        preamble(&input).with_native_input("reader", &contract(2), &SchemaSubset::full("other")),
        Err(NativeInputError::Definition)
    ));
}

#[test]
fn replay_keeps_the_original_provider_bytes_and_the_host_keeps_the_loss() {
    let mut fixture = Fixture::new();
    fixture.add(&Item::user(vec![ContentBlock::text("read")]));
    let original = contract(0);
    let subset = SchemaSubset::new("limited", ["minimum"]).with_inlined_refs();
    let legacy = preamble(&original);
    let legacy_bytes = legacy.to_bytes().unwrap();
    let reopened: RequestPreamble = serde_json::from_slice(&legacy_bytes).unwrap();
    assert!(reopened.native_projection("reader").is_none());
    assert_eq!(reopened.to_bytes().unwrap(), legacy_bytes);
    let bound = legacy
        .with_native_input("reader", &original, &subset)
        .unwrap();
    let old_ref = bound.store(&fixture.store).unwrap();
    fixture.epoch.preamble_ref = old_ref;
    fixture.preamble = serde_json::from_slice(&load_object(&fixture.store, &old_ref)).unwrap();
    assert_eq!(fixture.preamble, bound);
    let loss = &fixture
        .preamble
        .native_projection("reader")
        .unwrap()
        .stripped;
    assert_eq!(loss[0].location, "/properties/before/minimum");
    let provider = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
    let prepared = fixture
        .prepare_for("claude-sonnet-4-6", &NoHooks, &provider)
        .unwrap();
    let wire = load_object(&fixture.store, &prepared.input.request_ref);
    let body: Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(
        body["tools"][0]["input_schema"],
        json!({
            "type":"object","properties":{"before":{"type":"integer"}},
            "required":["before"],"additionalProperties":false
        })
    );
    assert!(!body.to_string().contains("private output"));
    assert!(!body.to_string().contains("@builtin"));
    let changed = contract(5);
    fixture.preamble = preamble(&changed)
        .with_native_input("reader", &changed, &subset)
        .unwrap();
    assert_ne!(fixture.preamble.object_ref().unwrap(), old_ref);
    assert!(matches!(
        fixture.prepare_for("claude-sonnet-4-6", &NoHooks, &provider),
        Err(PrepareError::PreambleMismatch { .. })
    ));
    assert_eq!(
        load_object(&fixture.store, &prepared.input.request_ref),
        wire
    );
    let saved: RequestPreamble =
        serde_json::from_slice(&load_object(&fixture.store, &old_ref)).unwrap();
    let checked = saved
        .native_contract("reader", original.canonical(), None, &SchemaCache::new())
        .unwrap();
    assert!(checked.validate(&json!({"before":0})).is_ok());
    assert!(changed.validate(&json!({"before":0})).is_err());
}
