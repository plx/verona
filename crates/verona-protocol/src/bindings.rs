//! Generate client types and check the committed artifacts for drift (#292).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::Path,
};

use schemars::JsonSchema;
use serde_json::{Value, json};
use ts_rs::{Config, TS, TypeVisitor};

use crate::{
    command::{COMMANDS, ClientCommand, CommandMethod, Interaction, LOCAL_COMMANDS},
    event::{ClientEvent, ErrorInfo, Rejection, testing::schema_tags},
    wire::{self, Approvals, Initialize, Initialized, Questions, SessionRef, Subscribe},
};

// Enumerate roots only. Both generators walk references to the nested Rust types.
#[expect(
    dead_code,
    reason = "never built; only its schema and TypeScript derives are used"
)]
#[derive(JsonSchema, TS)]
struct Roots {
    command: ClientCommand,
    event: ClientEvent,
    initialize: Initialize,
    initialized: Initialized,
    session: SessionRef,
    subscribe: Subscribe,
    approvals: Approvals,
    questions: Questions,
    error: ErrorInfo,
    rejection: Rejection,
}

fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/$defs/{name}")})
}

fn method(name: &str, params: Value, request: bool) -> Value {
    let mut envelope = json!({
        "type":"object","required":["jsonrpc","method","params"],
        "properties":{"jsonrpc":{"const":"2.0"},"method":{"const":name}}
    });
    envelope["properties"]["params"] = params;
    if request {
        envelope["properties"]["id"] = reference("RpcId");
    } else {
        envelope["additionalProperties"] = json!(false);
    }
    envelope
}

// Derive the expected set from the serde-tagged enum, independently of what
// a connection can advertise. Only explicit local commands are exempt.
fn methods_by_tag(
    roots: &Value,
    commands: &[CommandMethod],
) -> Result<BTreeMap<&'static str, &'static str>, String> {
    let mut expected = schema_tags(roots, "Command", "type");
    let variants = roots["$defs"]["Command"]["oneOf"].as_array().unwrap();
    if expected.len() != variants.len() {
        return Err("duplicate command type in the generated schema".to_owned());
    }
    for &local in LOCAL_COMMANDS {
        if !expected.remove(local) {
            return Err(format!("unknown or duplicate local command tag {local}"));
        }
    }
    let mut methods = BTreeMap::new();
    for command in commands {
        if methods.insert(command.tag, command.name).is_some() {
            return Err(format!(
                "duplicate command descriptor for {} ({})",
                command.tag, command.name
            ));
        }
        if !expected.remove(command.tag) {
            return Err(format!("unexpected wire command tag {}", command.tag));
        }
    }
    if !expected.is_empty() {
        return Err(format!("missing wire command descriptors for {expected:?}"));
    }
    Ok(methods)
}

fn schema() -> Value {
    let roots = serde_json::to_value(schemars::schema_for!(Roots)).unwrap();
    let methods = methods_by_tag(&roots, COMMANDS).unwrap();
    let mut defs = roots["$defs"].clone();
    let mut requests = vec![
        method(wire::INITIALIZE, reference("Initialize"), true),
        method(wire::SUBSCRIBE, reference("Subscribe"), true),
        method(wire::UNSUBSCRIBE, reference("SessionRef"), true),
    ];
    let variants = defs["Command"]["oneOf"]
        .as_array()
        .expect("tagged command union");
    for variant in variants {
        let kind = variant["properties"]["type"]["const"]
            .as_str()
            .expect("Rust command tag");
        if LOCAL_COMMANDS.contains(&kind) {
            continue;
        }
        let mut params = variant.clone();
        params["properties"].as_object_mut().unwrap().remove("type");
        params["properties"]["command_id"] = reference("CommandId");
        let required = params["required"].as_array_mut().unwrap();
        required.retain(|field| field != "type");
        required.push(json!("command_id"));
        params["not"] = json!({"required":["type"]});
        requests.push(method(methods[kind], params, true));
    }
    defs["RpcId"] = json!({"type":["string","number","null"]});
    defs["Request"] = json!({"oneOf":requests});
    defs["Notification"] = json!({"oneOf":[
        method(wire::EVENT,reference("ClientEvent"),false),
        method(Interaction::Approvals.notification(),reference("Approvals"),false),
        method(Interaction::Questions.notification(),reference("Questions"),false),
        method(wire::SUBSCRIPTION_CLOSED,reference("SessionRef"),false),
        method(wire::SUBSCRIPTION_ERROR,json!({"type":"object","required":["session","error"],"properties":{"session":reference("SessionId"),"error":reference("ErrorInfo")}}),false)
    ]});
    let mut names = BTreeSet::new();
    for kind in ["Request", "Notification"] {
        for frame in defs[kind]["oneOf"].as_array().unwrap() {
            let name = frame["properties"]["method"]["const"].as_str().unwrap();
            assert!(names.insert(name), "duplicate wire method {name}");
        }
    }
    let response = |field: &str, payload: Value| {
        let other = if field == "result" { "error" } else { "result" };
        json!({"type":"object","additionalProperties":false,"not":{"required":[other]},"required":["jsonrpc","id",field],"properties":{
            "jsonrpc":{"const":"2.0"},"id":reference("RpcId"),(field):payload}})
    };
    defs["Reply"] = json!({"oneOf":[
        response("result",json!({"oneOf":[reference("Initialized"),reference("SessionRef")]})),
        response("error",json!({"type":"object","required":["code","message"],"properties":{"code":{"type":"integer"},"message":{"type":"string"},"data":true}}))
    ]});
    json!({"$schema":roots["$schema"],"title":"Verona wire frame","$defs":defs,"oneOf":[
        reference("Request"), reference("Notification"), reference("Reply"),
        {"type":"array","minItems":1,"items":reference("Request")},
        {"type":"array","minItems":1,"items":reference("Reply")}
    ]})
}

fn command_methods() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|command| command.name)
}

struct Declarations {
    config: Config,
    types: BTreeMap<String, String>,
}

impl TypeVisitor for Declarations {
    fn visit<T: TS + 'static + ?Sized>(&mut self) {
        if T::output_path().is_none() {
            return;
        }
        let name = T::ident(&self.config);
        if self.types.contains_key(&name) {
            return;
        }
        self.types.insert(name, T::decl(&self.config));
        T::visit_dependencies(self);
    }
}

mod typescript;

#[test]
fn command_coverage_names_missing_duplicate_and_unclassified_tags() {
    let mut roots = serde_json::to_value(schemars::schema_for!(Roots)).unwrap();
    let capabilities = ["pending_approvals".into(), "structured_questions".into()];
    let mut fixture: Vec<_> = wire::available_commands(&capabilities).copied().collect();
    methods_by_tag(&roots, &fixture).unwrap();
    fixture.retain(|method| method.tag != "invoke_command");
    let missing = methods_by_tag(&roots, &fixture).unwrap_err();
    assert_eq!(
        missing,
        r#"missing wire command descriptors for {"invoke_command"}"#
    );
    fixture.push(fixture[0]);
    let duplicate = methods_by_tag(&roots, &fixture).unwrap_err();
    assert!(
        duplicate.contains("duplicate") && duplicate.contains("start_session"),
        "{duplicate}"
    );
    roots["$defs"]["Command"]["oneOf"]
        .as_array_mut()
        .unwrap()
        .push(json!({"properties":{"type":{"const":"new_command"}}}));
    let extra = methods_by_tag(&roots, COMMANDS).unwrap_err();
    assert!(extra.contains("new_command"), "{extra}");
}

#[test]
fn checked_in_client_bindings_match_the_protocol() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("bindings");
    let generated = [
        (
            "protocol.schema.json",
            format!("{}\n", serde_json::to_string_pretty(&schema()).unwrap()),
        ),
        ("protocol.ts", typescript::generate(&schema())),
    ];
    for (name, content) in generated {
        let path = manifest.join(name);
        if verona_testkit::env::flag("VERONA_UPDATE_PROTOCOL_BINDINGS") {
            std::fs::write(&path, &content).unwrap();
        }
        let checked_in = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            checked_in == content,
            "{name} is stale. Run `just protocol-bindings` and commit its output."
        );
    }
}

#[test]
fn exported_schema_validates_requests_batches_notifications_and_replies() {
    let validator = jsonschema::validator_for(&schema()).expect("all protocol references resolve");
    let session = "ses_00112233445566778899aabbccddeeff";
    let hello = json!({"jsonrpc":"2.0","id":-1,"method":"initialize","params":{"version":1}});
    let create =
        json!({"jsonrpc":"2.0","method":"session/start_session","params":{"command_id":"make"}});
    let send = json!({"jsonrpc":"2.0","id":"send","method":"session/send_message","params":{"command_id":"msg","session":session,"content":[{"kind":"text","text":"hi"}]}});
    let subscription = json!({"jsonrpc":"2.0","id":null,"method":"session/subscribe","params":{"session":session}});
    let reply = json!({"jsonrpc":"2.0","id":"send","result":{"session":session}});
    let error =
        json!({"jsonrpc":"2.0","id":null,"error":{"code":-32602,"message":"Invalid params"}});
    let note = json!({"jsonrpc":"2.0","method":"session/approvals","params":{"session":session,"pending":[]}});
    for value in [
        &hello,
        &create,
        &send,
        &subscription,
        &reply,
        &error,
        &note,
        &json!([hello, create, send]),
        &json!([reply, error]),
    ] {
        assert!(validator.is_valid(value), "{value}");
    }
    for value in [
        json!([]),
        json!([hello, reply]),
        json!({"id":1,"method":"initialize","params":{"version":1}}),
        json!({"jsonrpc":"2.0","id":true,"method":"initialize","params":{"version":1}}),
        json!({"jsonrpc":"2.0","id":1,"method":"session/shutdown","params":{"command_id":"end"}}),
        json!({"jsonrpc":"2.0","id":1,"method":"session/subscribe","params":{"session":"not a session id"}}),
        json!({"jsonrpc":"2.0","id":1,"method":"session/start_session","params":{"command_id":"x","type":"start_session"}}),
        json!({"jsonrpc":"2.0","id":1,"result":{"session":session},"error":{"code":-32602,"message":"Invalid params"}}),
    ] {
        assert!(!validator.is_valid(&value), "{value}");
    }
}
