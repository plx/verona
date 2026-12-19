//! Archive retrieval through the normal session writer (#272).

use super::*;
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_core::api::Engine;
use verona_core::scheduler::SchedulerConfig;
use verona_model::{entry::EntryBody, refs::SourceRef};
use verona_permissions::approval::{
    ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalRequest, Approver, ApproverUnavailable,
};
use verona_testkit::scripted::Matcher;

#[derive(Debug)]
struct ScopeApprover;

#[async_trait]
impl Approver for ScopeApprover {
    async fn approve(&self, _: &ApprovalRequest) -> Result<ApprovalDecision, ApproverUnavailable> {
        Ok(ApprovalDecision::AllowOnce)
    }
}

fn tool_result(provider: &ScriptedProvider, call: &str) -> ToolResultBlock {
    provider
        .canonical_requests()
        .last()
        .expect("provider received a request")
        .items
        .iter()
        .flat_map(|i| i.item.tool_results())
        .find(|r| r.call_id.as_str() == call)
        .expect("result sent to the model")
        .clone()
}

fn result(provider: &ScriptedProvider, call: &str) -> Value {
    let result = tool_result(provider, call);
    assert!(!result.is_error, "{result:?}");
    let [ContentBlock::Text(notice), ContentBlock::Text(text)] = result.content.as_slice() else {
        panic!("expected a labelled text result")
    };
    assert_eq!(notice.text, verona_permissions::provenance::TOOL_NOTICE);
    serde_json::from_str(&text.text).expect("tool produced JSON")
}

fn search_script(phrase: &'static str) -> Script {
    Script::new()
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Inspect the layers"})))
        .turn(Turn::new().tool_call("note", "scope_note", json!({"text":phrase})))
        .turn(Turn::new().tool_call(
            "finish",
            "scope_finish",
            json!({"narrative":"Audit complete"}),
        ))
        .turn(
            Turn::new()
                .expect(Matcher::declares_tool("archive_search"))
                .expect(Matcher::new(
                    "closed note is outside live context",
                    move |r| !Matcher::contains_text(phrase).matches(r),
                ))
                .tool_call("find", "archive_search", json!({"query":"stratigraphy"})),
        )
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("find"))
                .text("Found the note."),
        )
}

fn archive_engine(f: &Fixture, p: &ScriptedProvider) -> Engine {
    f.configured_builder(p.clone(), true)
        .with_archive_tools()
        .permissions(SchedulerConfig {
            approvals: ApprovalFlow::interactive(
                ApprovalConfig::default(),
                Arc::new(ScopeApprover),
            ),
            ..Default::default()
        })
        .build()
}

#[tokio::test]
async fn a_closed_note_loads_as_a_new_entry_with_its_original_receipt_after_resume() {
    let f = Fixture::new();
    let phrase = "stratigraphy measurements";
    let p = ScriptedProvider::new(search_script(phrase));
    let engine = archive_engine(&f, &p);
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    let found = result(&p, "find");
    let hit = found["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["handle"]["kind"] == "note")
        .expect("search found the archived note")
        .clone();
    assert_eq!(hit["snippet"], phrase);
    let state = handle.reader().state().unwrap();
    let receipt = state.notes.values().next().unwrap().defined_by;
    assert_eq!(hit["handle"]["event"], json!(receipt));
    let path = state.context.head().unwrap();
    let before = path.ids();
    let attempt = path
        .entries()
        .iter()
        .find_map(|e| match &e.body {
            EntryBody::ScopeResult {
                represented_attempt_id,
                ..
            } => Some(*represented_attempt_id),
            _ => None,
        })
        .expect("scope is collapsed");
    let closure = state.context.closure(attempt).unwrap().clone();
    let session = handle.id();
    drop(handle);
    drop(engine);

    p.push(
        Turn::new()
            .expect(Matcher::declares_tool("archive_load"))
            .tool_call("load", "archive_load", json!({"handle":hit["handle"]})),
    );
    p.push(
        Turn::new()
            .expect(Matcher::tool_result("load"))
            .text("Recovered."),
    );
    let engine = archive_engine(&f, &p);
    let handle = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session },
        ))
        .await
        .unwrap();
    handle
        .submit(ClientCommand::new(
            "retrieve",
            Command::SendMessage {
                session,
                content: vec![InputPart::text("Recover the selected note.")],
            },
        ))
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    let loaded = result(&p, "load");
    assert_eq!(loaded["handle"], hit["handle"]);
    assert_eq!(loaded["page"]["text"], phrase);
    let state = handle.reader().state().unwrap();
    let source = SourceRef::Event { event: receipt };
    let path = state.context.head().unwrap();
    assert!(path.ids().starts_with(&before));
    assert_eq!(state.context.closure(attempt), Some(&closure));
    let sources: Vec<_> = path
        .entries()
        .into_iter()
        .filter_map(|entry| match &entry.body {
            EntryBody::Content { source_refs, .. } if source_refs.contains(&source) => {
                Some((entry.id(), source_refs))
            }
            _ => None,
        })
        .collect();
    assert_eq!(sources.len(), 1);
    assert!(!before.contains(&sources[0].0));
    assert!(
        sources[0]
            .1
            .iter()
            .any(|r| matches!(r, SourceRef::Operation { .. }))
    );
    assert!(
        state
            .invocations
            .records()
            .any(|i| i.input.included_source_refs.contains(&source))
    );

    check_other_session(&engine, &p, &hit, &source).await;
}

async fn check_other_session(
    engine: &Engine,
    p: &ScriptedProvider,
    hit: &Value,
    source: &SourceRef,
) {
    let other = engine
        .open(ClientCommand::new(
            "other-session",
            Command::StartSession {
                cwd: None,
                controls: vec![],
            },
        ))
        .await
        .expect("second session fixture");
    p.push(
        Turn::new()
            .tool_call(
                "other-search",
                "archive_search",
                json!({"query":"stratigraphy"}),
            )
            .tool_call("foreign", "archive_load", json!({"handle":hit["handle"]})),
    );
    p.push(
        Turn::new()
            .expect(Matcher::tool_result("foreign"))
            .text("No access."),
    );
    other
        .submit(message(&other))
        .await
        .expect("second session fixture");
    other.wait_idle().await.expect("second session fixture");
    let found = result(p, "other-search");
    assert!(
        found["hits"]
            .as_array()
            .expect("second session fixture")
            .iter()
            .all(|h| h["handle"]["event"]["session_id"] == json!(other.id()))
    );
    assert!(tool_result(p, "foreign").is_error);
    assert!(
        !other
            .reader()
            .state()
            .expect("second session fixture")
            .invocations
            .records()
            .any(|i| i.input.included_source_refs.contains(source))
    );
}

#[tokio::test]
async fn enabling_archive_tools_on_resume_preserves_an_older_frozen_preamble() {
    let f = Fixture::new();
    let old = f.builder(Script::new()).build();
    let handle = old.open(start()).await.unwrap();
    let session = handle.id();
    drop(handle);
    drop(old);
    let p = ScriptedProvider::new(Script::new().turn(Turn::new().text("ready")));
    let current = f
        .builder_with_provider(p.clone())
        .with_archive_tools()
        .build();
    let handle = current
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session },
        ))
        .await
        .unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    let requests = p.canonical_requests();
    assert!(
        !requests[0]
            .preamble
            .tools
            .iter()
            .any(|t| t.spec.name().starts_with("archive_"))
    );
}
