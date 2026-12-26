//! Model-entered scope history through serve, inspect and cold resume (#629, #683).

use super::super::project_store;
use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, stdio, timeout,
};
use serde_json::{Value, json};
use std::sync::Arc;
use verona_content::item::{Item, Role};
use verona_core::session::{Session, SessionEnv};
use verona_permissions::provenance::TOOL_NOTICE;
use verona_store::{layout::ProjectStore, objects::FsObjectStore};
use verona_tokens::estimator::{EstimatorRegistry, TokenizerFamily};
use verona_tokens::heuristic::MESSAGE_OVERHEAD_TOKENS;
use verona_types::MediaType;

const GOAL: &str = "Check the local greeting report.";
const EVIDENCE: &str = "GREETING fixture-729";
const REJECTION: &str = "Report whether the greeting passed.";
const RESULT: &str = "The greeting check passed.";

fn call(id: &str, tool: &str, arguments: &Value) -> String {
    super::super::response_with(
        &json!({"type":"tool_use","id":id,"name":tool,"input":{}}),
        &json!({"type":"input_json_delta","partial_json":arguments.to_string()}),
        "tool_use",
    )
}

async fn provider() -> MockServer {
    let server = MockServer::start().await;
    let turns = [
        call("open", "scope_enter", &json!({"goal":GOAL})),
        call(
            "search",
            "grep",
            &json!({"pattern":"GREETING","path":"report.txt","output_mode":"content"}),
        ),
        call("draft", "scope_finish", &json!({"narrative":"Checked."})),
        call("finish", "scope_finish", &json!({"narrative":RESULT})),
        response(),
        response(), // Cold resume.
    ];
    for (priority, turn) in (1..).zip(turns) {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(turn, "text/event-stream"))
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    server
}

async fn run_scope(fixture: &Fixture, endpoint: &str) -> (String, Vec<String>) {
    // The host permits these tools. The user must still review each proposed
    // change to the scope stack through the regular approval channel.
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("create fixture host config");
    std::fs::write(
        config.join("config.toml"),
        r"
        [[permissions.rules]]
        effect='allow'
        tool={name='scope_enter'}
        [[permissions.rules]]
        effect='allow'
        tool={name='scope_finish'}
    ",
    )
    .expect("permit the two scope tools");
    std::fs::write(fixture.root.join("report.txt"), EVIDENCE).expect("write greeting report");
    let (mut child, mut client) = stdio(fixture, endpoint, true);
    let session = client.prompt().await;
    let mut invocations = Vec::new();
    let mut reviews = [
        (5, "scope_enter", GOAL, json!({"kind":"allow_once"})),
        (
            6,
            "scope_finish",
            "Checked.",
            json!({"kind":"deny","message":REJECTION}),
        ),
        (7, "scope_finish", RESULT, json!({"kind":"allow_once"})),
    ]
    .into_iter();
    loop {
        let frame = client
            .until(|n| {
                let event = &n["params"]["event"];
                if event["type"] == "invocation_started" {
                    invocations.push(
                        event["invocation"]
                            .as_str()
                            .expect("invocation ID")
                            .to_owned(),
                    );
                }
                (n["method"] == "session/approvals" && n["params"]["pending"][0].is_object())
                    || (event["type"] == "invocation_finished"
                        && event["output"].to_string().contains("Hello."))
            })
            .await;
        if frame["method"] != "session/approvals" {
            break;
        }
        let question = &frame["params"]["pending"][0];
        let (id, name, text, answer) = reviews.next().expect("unexpected approval");
        assert_eq!(question["tool"], name);
        assert!(
            question["summary"]
                .as_str()
                .expect("proposal summary")
                .contains(text),
            "{question}"
        );
        assert!(
            question["explanation"]
                .as_str()
                .expect("approval reason")
                .contains("scope proposals"),
            "{question}"
        );
        client
            .send(
                id,
                "session/answer_approval",
                json!({
                    "session":session,"command_id":format!("review-{id}"),
                    "approval":question["approval"],"answer":answer
                }),
            )
            .await;
    }
    assert_eq!(reviews.len(), 0);
    assert_eq!(invocations.len(), 5);
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .expect("server shutdown deadline")
            .expect("wait for server")
            .success()
    );
    (
        session.as_str().expect("session ID").to_owned(),
        invocations,
    )
}

async fn inspect_output(fixture: &Fixture, session: &str, args: &[&str]) -> String {
    let output = timeout(
        DEADLINE,
        fixture
            .subcommand("", "inspect")
            .env_remove("ANTHROPIC_API_KEY")
            .args(args)
            .args(["--session", session])
            .output(),
    )
    .await
    .expect("inspector deadline")
    .expect("run inspector");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("inspector UTF-8")
}

async fn inspect(fixture: &Fixture, session: &str, args: &[&str]) -> Value {
    let mut args = args.to_vec();
    args.push("--json");
    serde_json::from_str(&inspect_output(fixture, session, &args).await).expect("inspector JSON")
}

fn blocks(messages: &Value) -> impl Iterator<Item = &Value> {
    messages
        .as_array()
        .expect("Messages request")
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
}

fn result_for<'a>(messages: &'a Value, id: &str) -> &'a Value {
    let mut results =
        blocks(messages).filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == id);
    let result = results
        .next()
        .unwrap_or_else(|| panic!("missing result for {id}"));
    assert!(results.next().is_none(), "duplicate result for {id}");
    result
}

fn check_transitions(history: &Value) {
    let changes = history["transitions"].as_array().expect("transition rows");
    let finishes: Vec<_> = changes
        .iter()
        .filter(|r| r["operation"] == "scope.finish")
        .collect();
    // The rejected draft must not create another committed finish.
    assert_eq!(finishes.len(), 1);
    let finish = finishes[0];
    assert_eq!(finish["class"], "cut_and_extend");
    assert!(finish["cost"]["tokens_billed_again"].is_u64());
    let enter = changes
        .iter()
        .find(|row| row["operation"] == "scope.enter")
        .expect("model opened an attempt");
    assert_eq!(enter.get("cost"), Some(&Value::Null));
    assert!(enter["opened"][0].is_string());
    assert_eq!(enter["opened"], finish["closed"]);
    let decision = &finish["decision"];
    assert_eq!(decision["type"], "recorded");
    assert_eq!(decision["policy_id"], "pol_scope.approval@1");
    assert!(decision["proposal_id"].is_string());
    assert!(!history.to_string().contains(EVIDENCE));
    assert!(!history.to_string().contains(REJECTION));
}

// The first draft has no transition. Find both decisions by their issuing
// invocation and use the returned positions to inspect a historical cut (#704).
fn finish_proposal<'a>(view: &'a Value, invocation: &str) -> &'a Value {
    view["proposals"]
        .as_array()
        .expect("proposal rows")
        .iter()
        .find(|p| p["kind"] == "finish" && p["proposed_by"]["invocation_id"] == invocation)
        .expect("recorded finish proposal")
}

async fn check_decisions(fixture: &Fixture, session: &str, calls: &[String], history: &Value) {
    let decisions = inspect(fixture, session, &["decisions"]).await;
    assert_eq!(decisions["session_id"], session);
    assert_eq!(decisions["as_of_seq"], history["as_of_seq"]);
    assert_eq!(
        decisions["proposals"]
            .as_array()
            .expect("proposal rows")
            .len(),
        3
    );
    assert_eq!(decisions["signals"], json!([]));
    let rejected = finish_proposal(&decisions, &calls[2]);
    let accepted = finish_proposal(&decisions, &calls[3]);
    assert_ne!(rejected["proposal_id"], accepted["proposal_id"]);
    assert!(rejected["attempt_id"].is_string());
    assert_eq!(rejected["attempt_id"], accepted["attempt_id"]);
    for (p, decision) in [(rejected, "reject"), (accepted, "accept")] {
        assert_eq!(p["surface"], "tool_call");
        assert_eq!(p["proposed_by"]["type"], "model");
        assert_eq!(p["verdict"]["decision"], decision);
        assert_eq!(p["verdict"]["mode"], "manual");
        assert_eq!(p["verdict"]["decided_by"], json!({"type":"user"}));
        assert_eq!(p["verdict"]["policy_id"], "pol_scope.approval@1");
    }
    assert_eq!(rejected.get("committed_by"), Some(&Value::Null));
    assert!(rejected["verdict"]["reason_ref"].is_string());
    let finish = history["transitions"]
        .as_array()
        .expect("transition rows")
        .iter()
        .find(|t| t["operation"] == "scope.finish")
        .expect("carrying transition");
    assert_eq!(accepted["proposal_id"], finish["decision"]["proposal_id"]);
    assert_eq!(accepted["committed_by"]["seq"], finish["seq"]);
    assert_eq!(accepted["committed_by"]["event_id"], finish["event_id"]);
    let text = inspect_output(fixture, session, &["decisions"]).await;
    for label in [
        "Verdict reject  by user",
        "Verdict accept  by user",
        "No transition recorded",
    ] {
        assert!(text.contains(label), "{text}");
    }
    for private in [GOAL, EVIDENCE, REJECTION, RESULT, "Checked."] {
        assert!(!text.contains(private));
        assert!(!decisions.to_string().contains(private));
    }
    let at = |mark: &Value| mark["seq"].as_u64().expect("event position").to_string();
    let proposed = at(&accepted["defined_by"]);
    let before = inspect(fixture, session, &["decisions", "--through", &proposed]).await;
    let pending = finish_proposal(&before, &calls[3]);
    assert_eq!(pending.get("verdict"), Some(&Value::Null));
    assert_eq!(pending.get("committed_by"), Some(&Value::Null));
    assert_eq!(finish_proposal(&before, &calls[2]), rejected);
    let verdict = at(&accepted["verdict"]["defined_by"]);
    let after = inspect(fixture, session, &["decisions", "--through", &verdict]).await;
    let approved = finish_proposal(&after, &calls[3]);
    assert_eq!(approved["verdict"], accepted["verdict"]);
    assert_eq!(approved.get("committed_by"), Some(&Value::Null));
}

fn check_closed(messages: &Value) {
    let calls: Vec<_> = blocks(messages)
        .filter(|b| b["type"] == "tool_use")
        .map(|b| {
            (
                b["id"].as_str().expect("call ID"),
                b["name"].as_str().expect("tool name"),
            )
        })
        .collect();
    assert_eq!(calls, [("open", "scope_enter")]);
    assert!(
        result_for(messages, "open")["content"]
            .to_string()
            .contains(RESULT)
    );
    let body = messages.to_string();
    for hidden in ["Opened a", EVIDENCE, REJECTION] {
        assert!(!body.contains(hidden), "{hidden} leaked into the parent");
    }
}

// Human views unpack the stored text. JSON views keep the original values (#632).
async fn check_display(
    fixture: &Fixture,
    session: &str,
    attempt: &Value,
    selected: &Value,
) -> String {
    assert_eq!(
        attempt["goal"],
        serde_json::to_string(GOAL).expect("goal object")
    );
    assert_eq!(
        attempt["narrative"],
        serde_json::to_string(RESULT).expect("narrative object")
    );
    let projection = selected["entry"]["projection_id"]
        .as_str()
        .expect("projection");
    let stored = serde_json::to_string(&Item::text(Role::User, RESULT)).expect("stored projection");
    assert_eq!(attempt["projection_contents"][projection], stored);
    assert_eq!(selected["content"], stored);

    let tree = inspect_output(fixture, session, &["scopes"]).await;
    assert!(tree.lines().any(|line| line.ends_with(GOAL)), "{tree}");
    assert_eq!(
        tree.lines().filter(|line| line.ends_with(RESULT)).count(),
        2,
        "{tree}"
    );
    let context = inspect_output(fixture, session, &["context"]).await;
    assert!(
        context.lines().any(|line| line.trim() == RESULT),
        "{context}"
    );
    tree
}

// Another session in the same project can legitimately put the exact bytes
// of a model's scope records as a literal report. The first media type sticks.
fn write_literals(fixture: &Fixture, expected: &MediaType) {
    let store = Arc::new(project_store(fixture));
    let writer = Session::create(SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    ))
    .expect("open plain-text writer");
    for raw in [
        serde_json::to_vec(GOAL).expect("serialized goal"),
        serde_json::to_vec(RESULT).expect("serialized narrative"),
        serde_json::to_vec(&Item::text(Role::User, RESULT)).expect("serialized projection"),
    ] {
        let id = writer
            .put(&MediaType::TEXT_UTF8, &raw)
            .expect("store literal text");
        let object = writer.reader().object(id).expect("read shared object");
        assert_eq!(object.bytes, raw);
        assert_eq!(&object.meta.media_type, expected);
    }
}

// A check records the actual duration in its narrative. Replay that same
// journal against objects put in the opposite order so every byte is fixed.
#[cfg(unix)]
pub(crate) async fn check_repair_display(
    fixture: &Fixture,
    session: &str,
    attempt: &Value,
    check: &str,
) {
    use verona_store::objects::ObjectStore;

    let brief = format!("Repair the failed check: {check}");
    let headline = format!("Check passed: {check}");
    let tree = inspect_output(fixture, session, &["scopes"]).await;
    let context = inspect_output(fixture, session, &["context"]).await;
    let raw = inspect(fixture, session, &["context"]).await;
    assert!(tree.lines().any(|line| line.ends_with(&brief)), "{tree}");
    assert!(tree.lines().any(|line| line.ends_with(&headline)), "{tree}");
    assert!(
        context.lines().any(|line| line.trim() == headline),
        "{context}"
    );
    let narrative: String = serde_json::from_str(attempt["narrative"].as_str().unwrap()).unwrap();
    assert_eq!(
        tree.matches(&narrative.replace('\n', "\\n")).count(),
        2,
        "{tree}"
    );
    let transcript = || {
        use verona_core::api::SessionReader;
        use verona_model::id::Seq;
        use verona_protocol::event::{ClientEvent, Durable};

        let env = SessionEnv::for_project(&Arc::new(project_store(fixture)));
        let id = session.parse().unwrap();
        // A replay may not run on an async worker.
        tokio::task::spawn_blocking(move || {
            let reader = SessionReader::open(&env, id).unwrap();
            let head = reader.head().unwrap();
            let events = reader.transcript(Seq::ZERO, head).unwrap();
            let entered = events
                .iter()
                .position(|event| event.kind() == "scope_entered")
                .unwrap();
            let after = events[entered].seq().unwrap();
            assert_eq!(
                reader.transcript(after, head).unwrap(),
                events[entered + 1..]
            );
            events
                .into_iter()
                .filter_map(|event| {
                    let ClientEvent::Durable(row) = event else {
                        return None;
                    };
                    match row.event {
                        Durable::ScopeEntered { goal, .. } => Some(goal),
                        Durable::ScopeClosed { headline, .. } => headline,
                        _ => None,
                    }
                })
                .collect::<Vec<_>>()
        })
    };
    let expected = [brief, headline];
    assert_eq!(transcript().await.unwrap(), expected);
    check_repair_origins(fixture, session);
    let store = project_store(fixture);
    let alternate = FsObjectStore::open(fixture.root.join("text-first")).unwrap();
    let records = [&attempt["goal"], &attempt["narrative"]]
        .into_iter()
        .chain(attempt["projection_contents"].as_object().unwrap().values());
    for record in records {
        let bytes = record.as_str().unwrap().as_bytes();
        let original = store.objects().put(&MediaType::TEXT_UTF8, bytes).unwrap();
        assert!(!original.created);
        assert_eq!(original.meta.media_type, MediaType::JSON);
        alternate.put(&MediaType::TEXT_UTF8, bytes).unwrap();
        let second = alternate.put(&MediaType::JSON, bytes).unwrap();
        assert!(!second.created);
        assert_eq!(second.meta.media_type, MediaType::TEXT_UTF8);
        assert_eq!(second.meta.digest, original.meta.digest);
        std::fs::rename(
            alternate.object_path(&second.meta.digest),
            store.objects().object_path(&original.meta.digest),
        )
        .unwrap();
    }
    assert_eq!(transcript().await.unwrap(), expected);
    assert_eq!(inspect_output(fixture, session, &["scopes"]).await, tree);
    assert_eq!(
        inspect_output(fixture, session, &["context"]).await,
        context
    );
    assert_eq!(inspect(fixture, session, &["context"]).await, raw);
    assert_eq!(
        &inspect(fixture, session, &["scopes"]).await["attempts"][0],
        attempt
    );
}

#[cfg(unix)]
fn check_repair_origins(fixture: &Fixture, session: &str) {
    use verona_core::api::ScopeTextOrigins;
    use verona_model::{
        apply::{AnyEvent, Payload},
        state::SessionState,
    };

    let mut state = SessionState::default();
    let mut origins = ScopeTextOrigins::default();
    let mut missing_trigger = ScopeTextOrigins::default();
    let mut foreign_declaration = ScopeTextOrigins::default();
    let rows = super::super::session_events(fixture, session);
    let later_event = rows.last().unwrap().event_ref();
    for row in rows {
        let event = AnyEvent::from_raw(row).unwrap();
        state.apply(&event).unwrap();
        origins.observe(&state, &event);
        let mut altered = event.clone();
        if let AnyEvent::Known(envelope) = &mut altered
            && let Payload::ContextTransitionCommitted(t) = &mut envelope.data
            && !t.outcomes.is_empty()
        {
            t.trigger = None;
        }
        missing_trigger.observe(&state, &altered);
        let mut foreign = event.clone();
        if let AnyEvent::Known(envelope) = &mut foreign
            && matches!(&envelope.data, Payload::ContextTransitionCommitted(t) if !t.scopes.is_empty())
        {
            envelope.attribution = None;
        }
        foreign_declaration.observe(&state, &foreign);
        if let AnyEvent::Known(envelope) = &event
            && let Payload::ContextTransitionCommitted(t) = &envelope.data
            && let [outcome] = t.outcomes.as_slice()
        {
            let projection = &outcome.projections[0];
            assert!(origins.projection(outcome, projection));
            assert!(!missing_trigger.projection(outcome, projection));
            assert!(!foreign_declaration.projection(outcome, projection));
            let mut later = projection.clone();
            later.defined_by = later_event;
            assert!(!origins.projection(outcome, &later));
            let mut derived = projection.clone();
            derived.first_hand = false;
            assert!(!origins.projection(outcome, &derived));
            return;
        }
    }
    panic!("missing repair outcome");
}

async fn exercise_scope(text_first: bool) {
    let server = provider().await;
    let fixture = Fixture::new();
    if text_first {
        write_literals(&fixture, &MediaType::TEXT_UTF8);
    }
    let (session, calls) = run_scope(&fixture, &server.uri()).await;
    let first = if text_first {
        MediaType::TEXT_UTF8
    } else {
        MediaType::JSON
    };
    write_literals(&fixture, &first);
    let requests = server.received_requests().await.expect("model requests");
    assert_eq!(requests.len(), 5);
    let messages: Vec<_> = requests
        .iter()
        .map(|r| r.body_json::<Value>().expect("Messages request")["messages"].take())
        .collect();
    for request in &messages[1..4] {
        let ack = result_for(request, "open")["content"].to_string();
        assert!(ack.contains("Opened a") && ack.contains(GOAL));
    }
    let after_denial = &messages[3];
    assert!(
        result_for(after_denial, "search")["content"]
            .to_string()
            .contains(EVIDENCE)
    );
    let draft = result_for(after_denial, "draft");
    assert_eq!(draft["is_error"], true);
    assert!(draft["content"].to_string().contains(REJECTION));
    check_closed(&messages[4]);

    let history = inspect(&fixture, &session, &["transitions"]).await;
    check_transitions(&history);
    check_decisions(&fixture, &session, &calls, &history).await;

    let archived = ["invocation", &calls[3]];
    let input = inspect(&fixture, &session, &archived).await;
    assert_eq!(input["request"]["encoding"], "utf-8");
    assert_eq!(
        input["request"]["body"]
            .as_str()
            .expect("request bytes")
            .as_bytes(),
        requests[3].body
    );
    assert_eq!(input["invocation"]["accepted"], true);
    let revision = input["invocation"]["input"]["context_revision_id"]
        .as_str()
        .expect("archived revision");
    let earlier = inspect(&fixture, &session, &["context", "--revision", revision]).await;
    assert!(earlier["entries"].to_string().contains(EVIDENCE));
    check_result_costs(&earlier, after_denial);

    let (scopes, display) = check_views(&fixture, &session, &calls[0], &messages[4]).await;
    let resumed = timeout(
        DEADLINE,
        fixture
            .subcommand(&server.uri(), "sessions")
            .args(["resume", &session, "--prompt", "Continue.", "--json"])
            .output(),
    )
    .await
    .expect("cold resume deadline")
    .expect("run cold resume");
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let last = server
        .received_requests()
        .await
        .expect("model requests")
        .pop()
        .expect("resumed request")
        .body_json::<Value>()
        .expect("resumed Messages request");
    check_closed(&last["messages"]);
    assert_eq!(inspect(&fixture, &session, &archived).await, input);
    assert_eq!(
        check_views(&fixture, &session, &calls[0], &messages[4]).await,
        (scopes, display)
    );
}

/// What a context view should estimate for a tool result: the text the
/// model received, the untrusted-output notice included, plus the message
/// framing.
fn sent_cost(context: &Value, result: &Value) -> u64 {
    let family = TokenizerFamily::new(context["estimator"].as_str().expect("estimator name"));
    let estimator = EstimatorRegistry::default()
        .estimator(&family)
        .expect("known estimator");
    let texts = result["content"].as_array().expect("result blocks");
    assert_eq!(texts[0]["text"], TOOL_NOTICE);
    texts
        .iter()
        .map(|block| {
            let text = block["text"].as_str().expect("text block");
            estimator.count_text(text).tokens.get()
        })
        .fold(MESSAGE_OVERHEAD_TOKENS, u64::saturating_add)
}

fn check_result_costs(context: &Value, messages: &Value) {
    let mut checked = Vec::new();
    for row in context["entries"].as_array().expect("context entries") {
        let block = &row["content"]["content"][0];
        if block["type"] == "tool_result" {
            let id = block["call_id"].as_str().expect("answered call");
            let sent = result_for(messages, id);
            assert_eq!(row["estimated_tokens"], sent_cost(context, sent), "{id}");
            checked.push(id);
        }
    }
    assert_eq!(checked, ["open", "search", "draft"]);
}

async fn check_views(
    fixture: &Fixture,
    session: &str,
    opening: &str,
    closed: &Value,
) -> (Value, String) {
    let scopes = inspect(fixture, session, &["scopes"]).await;
    let attempts = scopes["attempts"].as_array().expect("attempts");
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(
        attempt["scope"]["goal_authority"],
        json!({"type":"model","invocation_id":opening})
    );
    assert_eq!(attempt["closure"]["disposition"], "completed");
    let context = inspect(fixture, session, &["context"]).await;
    let entries = context["entries"].as_array().expect("context entries");
    assert!(!context["entries"].to_string().contains(EVIDENCE));
    let selected = entries
        .iter()
        .find(|row| row["entry"]["kind"] == "scope_result")
        .expect("scope result");
    assert_eq!(
        selected["entry"]["represented_attempt_id"],
        attempt["attempt"]["id"]
    );
    assert_eq!(selected["entry"]["outcome_id"], attempt["outcome"]["id"]);
    // The result answers the call that opened the scope.
    assert_eq!(
        selected["estimated_tokens"],
        sent_cost(&context, result_for(closed, "open"))
    );
    let display = check_display(fixture, session, attempt, selected).await;
    (scopes, display)
}

#[tokio::test]
async fn a_model_scope_collapses_only_after_approval_and_keeps_its_exact_input() {
    exercise_scope(false).await;
}

#[tokio::test]
async fn a_model_scope_stays_readable_when_an_earlier_session_stored_identical_text() {
    exercise_scope(true).await;
}
