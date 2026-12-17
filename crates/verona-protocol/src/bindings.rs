//! Generate client types and check the committed artifacts for drift (#292).

use std::{collections::BTreeMap, fmt::Write, path::Path};

use schemars::JsonSchema;
use serde_json::{Value, json};
use ts_rs::{Config, TS, TypeVisitor};

use crate::{
    command::ClientCommand,
    event::{ClientEvent, ErrorInfo, Rejection},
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

fn schema() -> Value {
    let roots = serde_json::to_value(schemars::schema_for!(Roots)).unwrap();
    let mut defs = roots["$defs"].clone();
    let mut requests = vec![
        method("initialize", reference("Initialize"), true),
        method("session/subscribe", reference("Subscribe"), true),
        method("session/unsubscribe", reference("SessionRef"), true),
    ];
    let variants = defs["Command"]["oneOf"]
        .as_array()
        .expect("tagged command union");
    for variant in variants {
        let kind = variant["properties"]["type"]["const"]
            .as_str()
            .expect("Rust command tag");
        let name = format!("session/{kind}");
        if !command_methods().any(|method| method == name) {
            continue;
        }
        let mut params = variant.clone();
        params["properties"].as_object_mut().unwrap().remove("type");
        params["properties"]["command_id"] = reference("CommandId");
        let required = params["required"].as_array_mut().unwrap();
        required.retain(|field| field != "type");
        required.push(json!("command_id"));
        params["not"] = json!({"required":["type"]});
        requests.push(method(&name, params, true));
    }
    assert_eq!(requests.len(), 3 + command_methods().count());
    defs["RpcId"] = json!({"type":["string","number","null"]});
    defs["Request"] = json!({"oneOf":requests});
    defs["Notification"] = json!({"oneOf":[
        method("session/event",reference("ClientEvent"),false),
        method("session/approvals",reference("Approvals"),false),
        method("session/questions",reference("Questions"),false),
        method("session/subscription_closed",reference("SessionRef"),false),
        method("session/subscription_error",json!({"type":"object","required":["session","error"],"properties":{"session":reference("SessionId"),"error":reference("ErrorInfo")}}),false)
    ]});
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
    wire::COMMANDS
        .iter()
        .copied()
        .chain([wire::ANSWER, wire::ANSWER_QUESTION])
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
#[expect(
    clippy::disallowed_methods,
    reason = "VERONA_UPDATE_PROTOCOL_BINDINGS rewrites the checked-in bindings"
)]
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
        if std::env::var_os("VERONA_UPDATE_PROTOCOL_BINDINGS").is_some() {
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
