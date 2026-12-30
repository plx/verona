//! Cache reports for Messages requests that any adapter sent. Owned by #943.

use std::sync::Arc;

use serde_json::{Value, json};
use verona_core::session::{EventDraft, Session};
use verona_model::{
    apply::Payload,
    invocation::{InvocationInput, InvocationProgress, InvocationProgressed, WireDialect},
    refs::{ActorRef, EntryRef, SourceRef},
};
use verona_store::{catalog::ModelIndexer, layout::ProjectStore};

use super::{Fixture, diffs};

const HAIKU: &str = "us.anthropic.claude-haiku-5-5";
const SONNET: &str = "us.anthropic.claude-sonnet-4-6";

/// A Messages body as Bedrock receives it: the model is in the URL.
fn bedrock_body() -> Value {
    json!({
        "anthropic_version": "bedrock-2023-05-31",
        "max_tokens": 1024,
        "system": [{"type":"text","text":"Rules","cache_control":{"type":"ephemeral"}}],
        "messages": [{"role":"user","content":[{"type":"text","text":"Hello"}]}]
    })
}

/// The same request as Anthropic's own API receives it.
fn first_party_body(model: &str) -> Value {
    let mut body = bedrock_body();
    let fields = body.as_object_mut().expect("Messages body");
    fields.remove("anthropic_version");
    fields.insert("model".into(), json!(model));
    body
}

/// Records an answered invocation and returns its id.
pub(super) fn answered(
    s: &mut Session,
    adapter: &str,
    dialect: Option<WireDialect>,
    model: &str,
    body: &Value,
    (read, written): (u64, u64),
) -> String {
    let mut input = diffs::input(s, body.to_string().as_bytes(), None);
    input.adapter_id = adapter.into();
    input.wire_dialect = dialect;
    input.model_config_ref = s
        .put_json(&json!({"model": model}))
        .expect("store model settings");
    complete(s, input, (read, written))
}

/// Records that `input` was answered and returns its id.
fn complete(s: &mut Session, input: InvocationInput, (read, written): (u64, u64)) -> String {
    let invocation_id = input.invocation_id;
    let output_ref = s
        .put_json(&json!({"usage":{"cache_read_tokens":read,"cache_write_tokens":written}}))
        .expect("store output");
    let completed = InvocationProgressed {
        invocation_id,
        progress: InvocationProgress::OutputReceived { output_ref },
    };
    let mut commit = |payload| {
        s.commit(vec![EventDraft::new(
            s.next_id(),
            ActorRef::Harness,
            payload,
        )])
        .expect("record invocation");
    };
    commit(Payload::InvocationPrepared(input));
    commit(Payload::InvocationCompleted(completed));
    invocation_id.to_string()
}

/// The invocation, model, status and expected position of each report row.
fn report(fixture: &Fixture) -> Vec<[Value; 4]> {
    fixture.json(&["cache"])["invocations"]
        .as_array()
        .expect("report rows")
        .iter()
        .map(|row| {
            [
                row["invocation"].clone(),
                row["model"].clone(),
                row["cache"]["status"].clone(),
                row["cache"]["expected_through"].clone(),
            ]
        })
        .collect()
}

fn session(fixture: &Fixture) -> Session {
    let store = ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).expect("open store");
    diffs::session(&Arc::new(store))
}

#[test]
fn bedrock_requests_are_compared_per_model_and_beta_flags() {
    let fixture = Fixture::new();
    let mut s = session(&fixture);
    let mut send = |model: &str, body: &Value, usage| {
        let messages = Some(WireDialect::Messages);
        answered(&mut s, "bedrock", messages, model, body, usage)
    };
    let body = bedrock_body();
    let first = send(HAIKU, &body, (0, 5000));
    // Another model has its own cache, even for the same bytes.
    let other = send(SONNET, &body, (0, 5000));
    // Naming the model's default effort leaves its prefix unchanged.
    let mut explicit = body.clone();
    explicit["output_config"] = json!({"effort":"medium"});
    let missed = send(HAIKU, &explicit, (0, 0));
    // Anthropic takes the beta flags in a header, which starts a new history.
    let mut flagged = explicit;
    flagged["anthropic_beta"] = json!(["fixture-flag"]);
    let beta = send(HAIKU, &flagged, (0, 0));

    assert_eq!(
        report(&fixture),
        [
            [
                json!(first),
                json!(HAIKU),
                json!("no_known_prefix"),
                Value::Null
            ],
            [
                json!(other),
                json!(SONNET),
                json!("no_known_prefix"),
                Value::Null
            ],
            [
                json!(missed),
                json!(HAIKU),
                json!("expected_miss"),
                json!("/system/0")
            ],
            [
                json!(beta),
                json!(HAIKU),
                json!("no_known_prefix"),
                Value::Null
            ],
        ]
    );
    let text = fixture.output(&["cache"]);
    let rows: Vec<_> = text.lines().filter(|line| !line.starts_with(' ')).collect();
    assert_eq!(
        rows,
        [
            format!("{first} NoKnownPrefix   read 0   created 5000"),
            format!("{other} NoKnownPrefix   read 0   created 5000"),
            format!("{missed} ExpectedMiss   read 0   created 0"),
            format!("{beta} NoKnownPrefix   read 0   created 0"),
        ]
    );
    let text = fixture.output(&["invocation", &first]);
    let heading = format!("Invocation {first} (Responded)");
    assert_eq!(text.lines().next(), Some(heading.as_str()));
}

#[test]
fn the_adapter_id_selects_only_requests_recorded_without_a_dialect() {
    let fixture = Fixture::new();
    let mut s = session(&fixture);
    let model = "claude-haiku-5-5";
    let body = first_party_body(model);
    let mut send =
        |adapter: &str, dialect, usage| answered(&mut s, adapter, dialect, model, &body, usage);
    let old = send("anthropic", None, (0, 5000));
    send("bedrock", None, (0, 5000));
    send("anthropic", Some(WireDialect::Responses), (0, 5000));
    let new = send("anthropic", Some(WireDialect::Messages), (4096, 0));

    assert_eq!(
        report(&fixture),
        [
            [
                json!(old),
                json!(model),
                json!("no_known_prefix"),
                Value::Null
            ],
            [json!(new), json!(model), json!("hit"), json!("/system/0")],
        ]
    );
}

#[test]
fn each_kind_of_request_is_compared_with_the_last_one_of_its_kind() {
    let fixture = Fixture::new();
    let mut s = session(&fixture);
    let model = "claude-haiku-5-5";
    let entry = EntryRef {
        session_id: s.id(),
        entry_id: s.next_id(),
    };
    let instruction = s.put_json(&"Summarize.").expect("store instruction");
    // The first source of the conversation, a page summary, a handoff and a
    // request that this version does not know.
    let kinds = [
        ("Rules", SourceRef::Entry { entry }),
        (
            "Answer from the page",
            SourceRef::Operation {
                operation_id: s.next_id(),
            },
        ),
        (
            "Write a handoff",
            SourceRef::Object {
                object: instruction,
            },
        ),
        (
            "Something new",
            SourceRef::External {
                locator: "fixture".into(),
                digest: None,
            },
        ),
    ];
    let mut send = |usage| {
        for (system, source) in &kinds {
            let mut body = first_party_body(model);
            body["system"][0]["text"] = json!(system);
            let mut input = diffs::input(&mut s, body.to_string().as_bytes(), None);
            input.adapter_id = "anthropic".into();
            input.model_config_ref = s
                .put_json(&json!({"model": model}))
                .expect("store model settings");
            input.included_source_refs = vec![source.clone()];
            complete(&mut s, input, usage);
        }
    };
    send((0, 5000));
    send((0, 0));

    let rows = report(&fixture)
        .into_iter()
        .map(|[_, _, status, through]| (status, through));
    let first = (json!("no_known_prefix"), Value::Null);
    let second = (json!("expected_miss"), json!("/system/0"));
    let expected = [first, second].map(|row| vec![row; kinds.len()]).concat();
    assert_eq!(rows.collect::<Vec<_>>(), expected);
}
