//! Shared tool, command and rendering contracts for the native profile (#1581).

#![cfg(test)]

use serde::Deserialize;
use serde_json::{Value, json};
use verona_tools::validate::{
    NativeJsonError, NativeSchema, NativeSchemaError, SchemaBoundary, SchemaCache,
    decode_native_json,
};
use verona_types::resource::ResourceLabel;
use verona_types::{Blake3Digest, ByteSize};

use SchemaBoundary::{Arguments, Context, Outcome, Parameters, Success};

const CORPUS: &str = include_str!("fixtures/native-schema.json");

#[derive(Deserialize)]
struct Corpus {
    schema: Value,
    valid: Vec<Value>,
    invalid: Vec<Value>,
    invalid_schemas: Vec<Value>,
}

fn fixture_label() -> ResourceLabel {
    "@user//fixture:document".parse().unwrap()
}

fn bind(
    cache: &SchemaCache,
    boundary: SchemaBoundary,
    schema: &Value,
) -> Result<NativeSchema, NativeSchemaError> {
    cache.native(
        &fixture_label(),
        Blake3Digest::of(b"frozen"),
        boundary,
        schema.to_string().as_bytes(),
    )
}

#[test]
fn all_five_native_boundaries_use_the_same_corpus() {
    let cases: Corpus = serde_json::from_str(CORPUS).unwrap();
    let cache = SchemaCache::new();
    let boundaries = [Arguments, Parameters, Context, Success, Outcome];
    let shared = boundaries.map(|boundary| bind(&cache, boundary, &cases.schema).unwrap());
    let [tool, command, ..] = &shared;
    assert_eq!(cache.len(), 1);
    assert_eq!(tool.canonical(), &cases.schema);
    assert!(command.inlined().get("$defs").is_none());
    assert_eq!(command.inlined()["properties"]["before"]["minimum"], 0);
    assert_eq!(
        command.inlined()["properties"]["before"]["description"],
        "context"
    );
    let context = bind(
        &cache,
        Context,
        &json!({
            "type":"object", "properties":{"params":command.inlined()},
            "required":["params"], "additionalProperties":false
        }),
    )
    .unwrap();
    for (values, expected) in [(&cases.valid, true), (&cases.invalid, false)] {
        for value in values {
            let before = value.clone();
            for contract in &shared {
                assert_eq!(
                    contract.validate(value).is_ok(),
                    expected,
                    "{}",
                    contract.boundary()
                );
            }
            assert_eq!(context.validate(&json!({"params":value})).is_ok(), expected);
            assert_eq!(value, &before);
        }
    }
    for document in cases.invalid_schemas {
        for boundary in boundaries {
            assert!(bind(&cache, boundary, &document).is_err(), "{boundary}");
        }
    }
    assert_eq!(cache.len(), 2);
}

#[test]
fn only_prechecked_context_fields_can_use_the_expanded_budget() {
    let cache = SchemaCache::new();
    let mut source = json!({
        "type":"object","additionalProperties":false,
        "$defs":{"text":{"type":"string","description":"x".repeat(100_000)}},
        "properties":{}
    });
    for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
        source["properties"][name] = json!({"$ref":"#/$defs/text"});
    }
    let input = bind(&cache, Parameters, &source).unwrap();
    let embed = |host: &Value| {
        cache.embedded_context(
            &fixture_label(),
            Blake3Digest::of(b"context"),
            host.to_string().as_bytes(),
            "params",
            &input,
        )
    };
    let mut host = json!({
        "type":"object","additionalProperties":false,
        "properties":{"params":null},"required":["params"]
    });
    let assembled = embed(&host).unwrap();
    assert_eq!(assembled.boundary(), Context);
    // Even a cache hit must enforce the source limit on direct documents.
    let direct = cache
        .native(
            assembled.label(),
            assembled.revision(),
            Context,
            assembled.canonical().to_string().as_bytes(),
        )
        .unwrap_err();
    assert_eq!(direct.issues[0].code, "limit");

    host["properties"]["params"] = json!({"type":"integer"});
    assert_eq!(embed(&host).unwrap_err().issues[0].code, "context_field");
    host["properties"]["params"] = Value::Null;
    // Both sources fit separately, but together exceed 1 MiB expanded.
    host["description"] = json!("y".repeat(200_000));
    assert_eq!(embed(&host).unwrap_err().issues[0].code, "limit");
    // The host still has a 256 KiB source limit, even with a small input.
    host["description"] = json!("y".repeat(300_000));
    let small = bind(&cache, Success, &json!({"type":"integer"})).unwrap();
    let error = cache
        .embedded_context(
            &fixture_label(),
            Blake3Digest::of(b"context"),
            host.to_string().as_bytes(),
            "params",
            &small,
        )
        .unwrap_err();
    assert_eq!(error.issues[0].code, "limit");
}

#[test]
fn fragment_decoding_precedes_json_pointer_lookup_and_diagnostics() {
    let cache = SchemaCache::new();
    let mut source = json!({
        "$ref":"#/$defs/%63ount",
        "$defs":{
            "count":{"type":"integer","minimum":0},
            "%63ount":{"type":"string"},
            "%FF":{"type":"string"},
            "%zz":{"type":"string"}
        }
    });
    let schema = bind(&cache, Success, &source).unwrap();
    schema.validate(&json!(0)).unwrap();
    let error = schema.validate(&json!(-1)).unwrap_err();
    assert_eq!(error.issues[0].schema_pointer, "/$defs/count/minimum");
    source["$ref"] = json!("#/$defs/%2563ount");
    let literal = bind(&cache, Success, &source).unwrap();
    literal.validate(&json!("text")).unwrap();
    for invalid in ["#/$defs/%FF", "#/$defs/%zz"] {
        source["$ref"] = json!(invalid);
        assert!(bind(&cache, Success, &source).is_err());
    }
}

#[test]
fn definitions_are_local_schema_positions_and_are_always_checked() {
    let cache = SchemaCache::new();
    let root = json!({
        "$ref":"#/$defs/record",
        "$defs":{ "record": {"type":"object", "additionalProperties":false} }
    });
    assert!(
        bind(&cache, Arguments, &root)
            .unwrap()
            .validate(&json!({}))
            .is_ok()
    );
    for reference in [
        "https://example.invalid/schema",
        "file:///private/document",
        "/tmp/file",
        "relative.json",
        "#",
        "#/properties/a",
        "#/$defs/missing",
        "#/$defs/literal/default",
        "#/$defs/a~2b",
    ] {
        let document = json!({
            "type":"string", "$defs":{
                "literal":{"type":"string","default":"hello"},
                "unused":{"$ref":reference}
            }
        });
        let error = bind(&cache, Success, &document).unwrap_err();
        assert_eq!(error.issues[0].code, "reference");
        assert_eq!(error.issues[0].schema_pointer, "/$defs/unused/$ref");
    }
    for invalid in [
        json!({"type":"string", "pattern":"secret"}),
        json!({"type":"string", "x-verona":"filesystem"}),
        json!({"type":"number","minimum":"0"}),
        json!({"type":"array","items":true}),
        json!({"type":"array"}),
        json!({"type":"integer","examples":5}),
        json!({"type":"integer","anyOf":[]}),
        json!({"type":"string","$defs":{"a":{"$ref":"#/$defs/b"},"b":{"$ref":"#/$defs/a"}}}),
        json!({"$ref":"#/$defs/a","$defs":{"a":{"$ref":"#/$defs/a"}}}),
        json!({"$ref":"#/$defs/a","$defs":{"a":{"type":"integer"}},"minimum":0}),
        json!({"type":"object","additionalProperties":{} }),
        json!({"type":"string","additionalProperties":{"$ref":"file:///private"}}),
        json!({"type":"integer","$defs":{"bad":{"type":"integer","x-verona":{"required":"file"}}}}),
        json!({"type":["null", "object"]}),
    ] {
        assert!(bind(&cache, Success, &invalid).is_err());
    }
    let document = json!({
        "type":"string", "x-verona":{"type":"filesystem.path", "exists":true},
        "$defs":{ "x":{"type":"string", "const":"$ref"} }
    });
    let checked = bind(&cache, Success, &document).unwrap();
    assert!(checked.semantics_unavailable());
    assert!(checked.validate(&json!("not a real file")).is_ok());
}

#[test]
fn the_canonical_document_must_also_fit_when_the_host_rebinds_it() {
    let source = format!(
        r#"{{"type":"number","x-verona":{{"data":[{}0]}}}}"#,
        "1e5,".repeat(40_000)
    );
    assert!(ByteSize::from_len(source.len()) < ByteSize::from_kib(256));
    let error = SchemaCache::new()
        .native(
            &fixture_label(),
            Blake3Digest::of(b"frozen"),
            Success,
            source.as_bytes(),
        )
        .unwrap_err();
    assert_eq!(error.issues[0].code, "limit");
}

#[test]
fn a_changed_contract_or_dependency_is_new_and_each_boundary_is_checked_on_hits() {
    let cache = SchemaCache::new();
    let label = "@user//records:data".parse().unwrap();
    let revision = Blake3Digest::of(b"frozen");
    let source = br#"{"description":"output", "type":"string"}"#;
    let first = cache.native(&label, revision, Success, source).unwrap();
    let other = bind(
        &cache,
        Outcome,
        &json!({"type":"string","description":"output"}),
    )
    .unwrap();
    assert_ne!(other.label(), first.label());
    assert_eq!(first.revision(), revision);
    assert_eq!(first.boundary(), Success);
    assert_eq!(cache.len(), 1);
    for boundary in [Arguments, Parameters, Context] {
        assert!(cache.native(&label, revision, boundary, source).is_err());
    }
    let next = cache
        .native(&label, Blake3Digest::of(b"edited"), Success, source)
        .unwrap();
    assert_ne!(first.revision(), next.revision());
    let changed = bind(&cache, Success, &json!({"type":"number"})).unwrap();
    assert_eq!(cache.len(), 3);
    assert!(first.validate(&json!("ok")).is_ok());
    assert!(changed.validate(&json!("ok")).is_err());
    cache.get_or_compile(first.canonical()).unwrap();
    assert_eq!(cache.len(), 4);
}

#[test]
fn diagnostics_report_safe_canonical_locations_and_never_echo_data() {
    let cases: Corpus = serde_json::from_str(CORPUS).unwrap();
    let cache = SchemaCache::new();
    let schema = bind(&cache, Arguments, &cases.schema).unwrap();
    let failure = schema
        .validate(&json!({"before":-1,"format":"plain"}))
        .unwrap_err();
    assert_eq!(failure.issues[0].code, "range");
    assert_eq!(failure.issues[0].instance_pointer, "/before");
    assert_eq!(failure.issues[0].schema_pointer, "/$defs/count/minimum");
    assert_eq!(failure.revision, schema.revision());
    assert_eq!(failure.label.as_ref(), schema.label());
    assert_eq!(failure.boundary, Arguments);
    let missing = schema.validate(&json!({})).unwrap_err();
    assert_eq!(missing.issues[0].instance_pointer, "/format");

    let redacted = bind(&cache, Success, &json!({
        "type":"array", "items":{"type":"object","additionalProperties":false,
            "properties":{"/private/secret":{"type":"integer"}, "kind":{"type":"string", "enum":["secret"]}}}
    })).unwrap();
    let item =
        json!({"/private/secret":"secret", "unexpected_secret":"secret","kind":"secret payload"});
    let failure = redacted
        .validate(&Value::Array(vec![item; 12]))
        .unwrap_err();
    assert!(failure.omitted);
    assert_eq!(failure.issues.len(), 8);
    let shown = format!("{failure} {failure:?} {redacted:?}");
    assert!(!shown.contains("secret"));
    assert!(!shown.contains("/private/"));
    assert!(shown.contains("More problems omitted"));
}

#[test]
fn sources_instances_and_acyclic_expansion_are_bounded() {
    let cache = SchemaCache::new();
    let mut graph = json!({"$ref":"#/$defs/n12","$defs":{"n0":{"type":"string"}}});
    for i in 1..=12 {
        let reference = json!({"$ref":format!("#/$defs/n{}", i - 1)});
        graph["$defs"][format!("n{i}")] = json!({
            "type":"object", "additionalProperties":false, "properties":{"a":reference,"b":reference}
        });
    }
    let heavy = json!({
        "type":"object", "additionalProperties":false,
        "$defs":{"big":{"type":"string", "description":"x".repeat(210_000)}},
        "properties":{"a":{"$ref":"#/$defs/big"}, "b":{"$ref":"#/$defs/big"},
                      "c":{"$ref":"#/$defs/big"}, "d":{"$ref":"#/$defs/big"}}
    });
    for document in [
        graph,
        heavy,
        json!({"type":"string","description":"x".repeat(262_144)}),
    ] {
        assert_eq!(
            bind(&cache, Success, &document).unwrap_err().issues[0].code,
            "limit"
        );
    }
    assert!(cache.is_empty());
    let checked = bind(&cache, Success, &json!({"type":"string"})).unwrap();
    for value in [
        json!("x".repeat(1_048_576)),
        json!("\n".repeat(524_288)),
        (0..65).fold(Value::Null, |v, _| Value::Array(vec![v])),
    ] {
        assert_eq!(
            checked.validate(&value).unwrap_err().issues[0].code,
            "limit"
        );
    }
}

#[test]
fn one_document_no_duplicates_even_inside_literals_or_across_escape_spellings() {
    let limit = ByteSize::from_kib(1);
    for bad in [
        br#"{"a": [{"x":0,"\u0078":1}]}"#.as_slice(),
        br#"{"type":"string","type":"number"}"#,
        br#"{"type":"string"} {}"#,
        b"",
        &[0xff],
        format!("{}0{}", "[".repeat(65), "]".repeat(65)).as_bytes(),
    ] {
        assert_eq!(
            decode_native_json(bad, limit),
            Err(NativeJsonError::Invalid)
        );
        assert!(
            SchemaCache::new()
                .native(
                    &"@user//a:b".parse().unwrap(),
                    Blake3Digest::of(b"frozen"),
                    Success,
                    bad
                )
                .is_err()
        );
    }
    assert_eq!(
        decode_native_json(b"{} ", ByteSize::new(2)),
        Err(NativeJsonError::TooLarge)
    );
    assert_eq!(
        decode_native_json(b"{} ", ByteSize::new(3)).unwrap(),
        json!({})
    );
}
