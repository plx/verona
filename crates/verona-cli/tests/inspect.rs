//! Inspector CLI tests over an on-disk scripted session. Owned by #114.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

#[path = "inspect/cache.rs"]
mod cache;
#[path = "inspect/context.rs"]
mod context;
#[path = "inspect/decisions.rs"]
mod decisions;
#[path = "inspect/diffs.rs"]
mod diffs;
#[path = "inspect/escapes.rs"]
mod escapes;
#[path = "fixtures/hostile.rs"]
mod hostile;
#[path = "inspect/newest.rs"]
mod newest;
#[path = "inspect/settings.rs"]
mod settings;
#[path = "inspect/transitions.rs"]
mod transitions;

use std::{fs, path::PathBuf, process::Command, sync::Arc};

use serde_json::Value;
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_content::item::{Item, Role};
use verona_core::{
    r#loop::{AgentLoop, LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestCosts, RequestPreamble},
    session::{EventDraft, Session, SessionEnv},
};
use verona_model::{
    apply::Payload,
    control::ApprovalMode,
    cut::ProtocolRules,
    entry::ContextEntry,
    id::{AttemptId, IdGen, PolicyId, ProtocolGroupId, SessionId, SystemIdGen},
    outcome::{Elided, Outcome, Projection, Rung},
    proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict},
    refs::{ActorRef, EventRef},
    scope::{ClosureDisposition, Declaration, Scope, ScopeDraft},
    transition::{self, Enter, Finish, LifecycleDecision},
};
use verona_provider::adapter::Credentials;
use verona_store::{catalog::ModelIndexer, journal::Journal, layout::ProjectStore};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tokens::heuristic::HeuristicEstimator;
use verona_tools::registry::ToolRegistry;
use verona_types::MediaType;

/// A temporary directory for one test, removed on drop.
struct Fixture {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create fixture directory");
        Self {
            root: dir.path().to_path_buf(),
            _dir: dir,
        }
    }

    fn project(&self) -> PathBuf {
        StorageLayout::under_home(self.root.join("home"))
            .project_data(&ProjectIdentity::resolve(&self.root).expect("resolve fixture project"))
            .expect("project data")
            .dir()
            .to_owned()
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command("inspect", args)
    }

    fn command(&self, name: &str, args: &[&str]) -> std::process::Output {
        Command::new(verona_testkit::binary_path!("verona"))
            .current_dir(&self.root)
            .env("VERONA_HOME", self.root.join("home"))
            .arg(name)
            .args(args)
            .output()
            .expect("run verona")
    }

    fn output(&self, args: &[&str]) -> String {
        let result = self.run(args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).expect("inspector emitted UTF-8")
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        serde_json::from_str(&self.output(&args)).expect("parse inspector JSON")
    }
}

fn accepted(
    session: &Session,
    kind: ProposalKind,
    attempt_id: Option<AttemptId>,
    at: EventRef,
) -> LifecycleDecision {
    let proposal = Proposal {
        id: session.next_id(),
        kind,
        proposed_by: ActorRef::Harness,
        surface: ProposalSurface::Host,
        attempt_id,
        body_ref: session
            .put(&MediaType::TEXT_UTF8, b"proposal")
            .expect("store scope proposal"),
        informed_by: None,
        defined_by: at,
    };
    let verdict = Verdict {
        proposal_id: proposal.id,
        mode: ApprovalMode::AcceptAll,
        decided_by: ActorRef::Harness,
        policy_id: PolicyId::new("accept", 1).expect("valid policy ID"),
        decision: Decision::Accept,
        reason_ref: None,
        defined_by: at,
    };
    LifecycleDecision::Embedded {
        proposal: Box::new(proposal),
        verdict: Box::new(verdict),
    }
}

fn scope(session: &Session, goal: &str, declared: Declaration, at: EventRef) -> Scope {
    Scope::new(scope_draft(session, goal, declared, at))
}

fn scope_draft(session: &Session, goal: &str, declared: Declaration, at: EventRef) -> ScopeDraft {
    ScopeDraft {
        id: session.next_id(),
        goal_ref: session
            .put(&MediaType::TEXT_UTF8, goal.as_bytes())
            .expect("store scope goal"),
        goal_brief_ref: None,
        outcome_contract_ref: None,
        signal_hints: vec![],
        goal_authority: ActorRef::Harness,
        declared,
        revises: None,
        template_ref: None,
        defined_by: at,
    }
}

fn enter(session: &mut Session, goal: &str) -> AttemptId {
    let at = session.event_ref(session.next_id());
    let attempt = session.next_id();
    let scope = scope(session, goal, Declaration::Upfront, at);
    let transition = transition::enter(
        session.state(),
        Enter {
            expected_head: session.state().head_revision_id,
            revision_id: session.next_id(),
            scope,
            attempt_id: attempt,
            marker_id: session.next_id(),
            initial: vec![],
            trigger: None,
            decision: accepted(session, ProposalKind::Enter, None, at),
            defined_by: at,
        },
    )
    .expect("enter scope");
    session
        .commit(vec![EventDraft::new(
            at.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(transition)),
        )])
        .expect("commit scope entry");
    attempt
}

struct NoProtocolGroups;

impl ProtocolRules for NoProtocolGroups {
    fn group_complete(&self, _: ProtocolGroupId, _: &[&ContextEntry]) -> bool {
        panic!("the scripted turn calls no tools")
    }
}

fn outcome(session: &Session, attempt: AttemptId, at: EventRef) -> Outcome {
    let content = session
        .put(&MediaType::TEXT_UTF8, b"Check passed")
        .expect("store outcome");
    let projection = Projection {
        id: session.next_id(),
        rung: Rung::HEADLINE,
        content_ref: Some(content),
        selected_entries: vec![],
        stated_facts: vec![],
        elided: Elided::default(),
        authored_by: ActorRef::Harness,
        first_hand: true,
        defined_by: at,
    };
    Outcome {
        id: session.next_id(),
        attempt_id: attempt,
        narrative_ref: Some(content),
        structured_ref: None,
        projections: vec![projection],
        exports: vec![],
        notes: vec![],
        source_refs: vec![],
        signal_id: None,
        contract_check: None,
        template_ref: None,
        defined_by: at,
    }
}

fn finish(session: &mut Session, attempt: AttemptId) {
    let at = session.event_ref(session.next_id());
    finish_outcome(session, outcome(session, attempt, at));
}

fn finish_outcome(session: &mut Session, outcome: Outcome) {
    let at = outcome.defined_by;
    let attempt = outcome.attempt_id;
    let projection_id = outcome.projections[0].id;
    let transition = transition::finish(
        session.state(),
        Finish {
            expected_head: session.state().head_revision_id,
            revision_id: session.next_id(),
            disposition: ClosureDisposition::Completed,
            reason_ref: None,
            outcome,
            projection_id,
            result_entry_id: session.next_id(),
            operations: vec![],
            decision: accepted(session, ProposalKind::Finish, Some(attempt), at),
            trigger: None,
            defined_by: at,
        },
        &NoProtocolGroups,
        &SystemIdGen,
    )
    .expect("finish scope");
    session
        .commit(vec![EventDraft::new(
            at.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(transition)),
        )])
        .expect("commit scope finish");
}

#[tokio::test]
async fn inspects_exact_request_revisions_and_closed_nested_attempt() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let objects = Arc::clone(store.objects());
    let env = SessionEnv::new(Arc::<ProjectStore>::clone(&store), objects);
    let session = Session::create(env.clone()).unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        Script::new().turn(Turn::new().text("Checked.").tokens(2241, 3)),
    ));
    let mut agent = AgentLoop::start(
        session,
        LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(&provider),
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble: RequestPreamble::default(),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("scripted")),
        },
    )
    .unwrap();
    agent.submit(&Item::text(Role::User, "Run checks")).unwrap();
    let first_revision = agent
        .session()
        .state()
        .head_revision_id
        .unwrap()
        .to_string();
    agent.run().await.unwrap();
    provider.assert_finished();
    let mut session = agent.into_session();
    let invocation = session
        .state()
        .invocations
        .records()
        .next()
        .unwrap()
        .input
        .invocation_id
        .to_string();
    let session_id = session.id().to_string();
    // A plain-text goal can itself have the syntax of a JSON string.
    let outer = enter(&mut session, r#""Build""#);
    let inner = enter(&mut session, "Verify");
    finish(&mut session, inner);
    let head = session.head();
    // Reading objects must work without (re)initializing a writable store.
    let tmp = verona_store::layout::objects_staging_dir(store.dir());
    fs::remove_dir(&tmp).expect("empty writer temp directory");

    let input = fixture.json(&["invocation", &invocation]);
    let sent = provider.requests();
    assert_eq!(
        input["request"]["body"].as_str().unwrap().as_bytes(),
        sent[0].body.as_ref()
    );
    assert_eq!(input["request"]["encoding"], "utf-8");
    assert_eq!(input["input_reconciliation"]["reported"], 2241);
    assert_eq!(input["input_reconciliation"]["outside_margin"], true);
    let rendered = fixture.output(&["invocation", &invocation]);
    assert!(rendered.contains("outside margin"));
    assert!(!input["source_map"].as_object().unwrap().is_empty());
    assert!(rendered.contains("Source map"));

    let first = fixture.json(&["context", "--revision", &first_revision]);
    assert_eq!(first["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["entries"][0]["content"]["content"][0]["text"],
        "Run checks"
    );
    assert!(first["entries"][0]["estimated_tokens"].as_u64().unwrap() > 0);
    let current = fixture.json(&["context"]);
    let entries = current["entries"].as_array().unwrap();
    assert_eq!(entries.last().unwrap()["entry"]["kind"], "scope_result");
    assert_eq!(entries.last().unwrap()["content"], "Check passed");
    assert!(fixture.output(&["context"]).contains("Check passed"));

    let scopes = fixture.json(&["scopes"]);
    let attempts = scopes["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["attempt"]["id"], outer.to_string());
    assert_eq!(
        attempts[1]["attempt"]["parent_attempt_id"],
        outer.to_string()
    );
    assert_eq!(attempts[1]["depth"], 1);
    assert_eq!(attempts[1]["closure"]["disposition"], "completed");
    assert_eq!(attempts[1]["narrative"], "Check passed");
    let projection = attempts[1]["outcome"]["projections"][0]["id"]
        .as_str()
        .unwrap();
    assert_eq!(
        attempts[1]["projection_contents"][projection],
        "Check passed"
    );
    assert!(!tmp.exists());
    check_plain_text(&fixture, attempts);

    // Now use projected invocation rows, and search across a second,
    // newer session that contains no such invocation.
    store.load_session(session.id()).unwrap();
    Session::create(env).unwrap();
    assert_eq!(fixture.json(&["invocation", &invocation]), input);
    assert_eq!(
        fixture.json(&["context", "--session", &session_id]),
        current
    );
    assert_eq!(store.head(&session.id()).unwrap(), head);
}

fn check_plain_text(fixture: &Fixture, attempts: &[Value]) {
    assert_eq!(attempts[0]["goal"], r#""Build""#);
    let display = fixture.output(&["scopes"]);
    assert!(display.contains("Outcome "));
    assert!(display.lines().any(|line| line.ends_with(r#"  "Build""#)));
    assert!(display.lines().any(|line| line.ends_with("  Check passed")));
    assert!(
        fixture
            .output(&["context"])
            .lines()
            .any(|line| line == "  Check passed")
    );
    // No request can carry this host's plain-text result, so the view
    // says so and counts the text as one message.
    let context = fixture.json(&["context"]);
    let result = context["entries"].as_array().unwrap().last().unwrap();
    let error = context["preparation_error"].as_str().unwrap();
    let id = result["entry"]["id"].as_str().unwrap();
    let failed = format!("entry {id} could not be materialized: ");
    let cause = error.split_once(&failed).map(|(_, cause)| cause);
    assert!(cause.is_some_and(|cause| !cause.is_empty()), "{error}");
    let display = fixture.output(&["context"]);
    assert!(display.contains(&format!("No request can carry it: {error}")));
    assert_eq!(
        result["estimated_tokens"],
        RequestCosts::item_tokens(
            &Item::text(Role::User, "Check passed"),
            &HeuristicEstimator::default()
        )
        .get()
    );
}

#[tokio::test]
async fn host_literals_that_look_like_scope_records_keep_their_quotes_and_wrappers() {
    use futures::TryStreamExt;
    use verona_core::api::SessionReader;
    use verona_model::id::Seq;
    use verona_protocol::event::{ClientEvent, Durable};

    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let objects = Arc::clone(store.objects());
    let env = SessionEnv::new(Arc::<ProjectStore>::clone(&store), objects);
    let mut writer = Session::create(env.clone()).unwrap();
    writer.start_epoch(&RequestPreamble::default()).unwrap();
    writer
        .receive_user_message(&Item::text(Role::User, "Inspect"))
        .unwrap();
    let literal = r#""Check passed""#;
    let wrapper = serde_json::to_string(&Item::text(Role::User, "Check passed")).unwrap();
    let scope = enter(&mut writer, literal);
    let mut record = outcome(&writer, scope, writer.event_ref(writer.next_id()));
    record.narrative_ref = Some(
        writer
            .put(&MediaType::TEXT_UTF8, literal.as_bytes())
            .unwrap(),
    );
    record.projections[0].content_ref = Some(
        writer
            .put(&MediaType::TEXT_UTF8, wrapper.as_bytes())
            .unwrap(),
    );
    finish_outcome(&mut writer, record);
    let id = writer.id();
    let head = writer.head();
    drop(writer);

    let tree = fixture.output(&["scopes"]);
    assert_eq!(
        tree.lines().filter(|line| line.ends_with(literal)).count(),
        2
    );
    assert!(tree.lines().any(|line| line.ends_with(&wrapper)));
    assert!(
        fixture
            .output(&["context"])
            .lines()
            .any(|line| line.trim() == wrapper)
    );
    let reader = SessionReader::open(&env, id).unwrap();
    let replay: Vec<_> = reader
        .subscribe(Seq::ZERO)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert!(
        replay
            .iter()
            .any(|frame| matches!(frame, ClientEvent::Durable(row)
        if matches!(&row.event, Durable::ScopeEntered {goal, ..} if goal == literal)))
    );
    assert!(replay.iter().any(|frame| matches!(frame, ClientEvent::Durable(row)
        if matches!(&row.event, Durable::ScopeClosed { headline: Some(text), .. } if text == &wrapper))));
    assert_eq!(reader.head().unwrap(), head);
}

#[test]
fn inspecting_a_missing_project_creates_nothing() {
    let fixture = Fixture::new();
    let output = fixture.run(&["context"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("this project has no recorded sessions")
    );
    assert!(!fixture.root.join("home").exists());
}
