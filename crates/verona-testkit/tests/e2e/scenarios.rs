//! Full-engine scripted scenarios (#119). Each runs through the normal
//! loop, checks its effects, and reopens the journal and objects from disk.

#![expect(
    clippy::disallowed_methods,
    reason = "VERONA_SIM_SEED replays one interleaving seed"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::TryStreamExt;
use serde_json::{Value, json};
use verona_content::item::{Item, Role};
use verona_core::api::SessionReader;
use verona_core::r#loop::{AgentLoop, LoopConfig, LoopSetup, LoopStop};
use verona_core::prepare::{ModelConfig, RequestPreamble};
use verona_core::scheduler::SchedulerConfig;
use verona_core::session::{Clock, Session, SessionEnv};
use verona_exec::local::LocalEnvironment;
use verona_exec::process::Shell;
use verona_exec::shell_tool::{SharedEnvironment, ShellTool};
use verona_model::id::{IdGen, Seq, SessionId, SystemIdGen};
use verona_model::refs::Timestamp;
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_prompt::system::SystemPrompt;
use verona_protocol::event::ClientEvent;
use verona_provider::adapter::Credentials;
use verona_store::journal::SqliteJournal;
use verona_store::objects::FsObjectStore;
use verona_testkit::assert_golden;
use verona_testkit::golden::Fixtures;
use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
use verona_tools::context::EnvironmentHandle;
use verona_tools::registry::{ToolOrigin, ToolRegistry};
use verona_tools::tool::Tool;
use verona_tools_fs::{edit::EditTool, read::ReadTool, state::FileStateTracker};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let unique: SessionId = SystemIdGen.next_id();
        let path = std::env::temp_dir().join(format!("verona-e2e-{unique}"));
        std::fs::create_dir(&path).expect("unique test directory");
        Self(path)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct FixtureClock(verona_testkit::golden::TestClock);

impl Clock for FixtureClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(
            i64::try_from(self.0.now_millis()).expect("fixture timestamp fits i64"),
        )
    }
}

fn storage(path: &Path) -> SessionEnv {
    SessionEnv::new(
        Arc::new(SqliteJournal::open(&path.join("journal.sqlite")).expect("open fixture journal")),
        Arc::new(FsObjectStore::open(path.join("objects")).expect("open fixture object store")),
    )
}

struct Scenario {
    files: Workspace,
    model: Arc<ScriptedProvider>,
    agent: AgentLoop,
}

impl Scenario {
    fn start(script: Script, tools: Vec<Arc<dyn Tool>>) -> Self {
        let files = Workspace::new();
        let work = files.0.join("work");
        std::fs::create_dir(&work).expect("create working directory");
        let environment: SharedEnvironment = Arc::new(
            LocalEnvironment::new(&work)
                .expect("open local environment")
                .with_shell(Shell::system()),
        );
        let fixtures = Fixtures::new();
        let env = storage(&files.0)
            .with_ids(Arc::new(fixtures.ids))
            .with_clock(Arc::new(FixtureClock(fixtures.clock)));
        let session = Session::create(env).expect("create session");
        let model = Arc::new(ScriptedProvider::new(script));
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry
                .register(ToolOrigin::Builtin, tool)
                .expect("register scripted tools");
        }
        let setup = LoopSetup {
            adapter: model.clone(),
            credentials: Credentials::None,
            preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry),
            tools: Arc::new(registry),
            environment: Some(EnvironmentHandle::new(environment)),
            config: LoopConfig::new(ModelConfig::new("scripted")),
        };
        let mut agent = AgentLoop::start(
            session,
            setup.with_scope_tools().expect("install scope tools"),
        )
        .expect("start agent loop");
        let mut scheduler = SchedulerConfig::default();
        for name in ["edit", "shell", "scope_enter", "scope_finish"] {
            scheduler
                .rules
                .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
        }
        agent.set_scheduler(scheduler);
        Self {
            files,
            model,
            agent,
        }
    }

    async fn replay(self) -> Vec<Value> {
        self.model.assert_finished();
        let id = self.agent.session().id();
        let live = self.agent.session().state().clone();
        drop(self.agent);
        let env = storage(&self.files.0);
        let reopened = Session::open(env.clone(), id).expect("reopen session from disk");
        assert_eq!(*reopened.state(), live);
        let reader = SessionReader::open(&env, id).expect("reopen session reader");
        let events: Vec<ClientEvent> = reader
            .subscribe(Seq::ZERO)
            .expect("subscribe from the beginning")
            .try_collect()
            .await
            .expect("read durable events");
        let work = self
            .files
            .0
            .join("work")
            .canonicalize()
            .expect("resolve the workspace");
        events
            .into_iter()
            .map(|event| {
                let mut event = json!(event);
                if let Some(path) = event.pointer_mut("/event/result/structured/path")
                    && Path::new(path.as_str().expect("file-tool path is a string")).is_absolute()
                {
                    let relative = Path::new(path.as_str().expect("file-tool path is a string"))
                        .strip_prefix(&work)
                        .expect("file is in the fixture workspace");
                    *path = json!(format!("[workspace]/{}", relative.display()));
                }
                event
            })
            .collect()
    }
}

// ShellTool includes elapsed runtime in its structured and text results.
// Keep the exit status, bytes, and output, which the scenario can reproduce.
fn normalize_duration(events: &mut [Value]) {
    for row in events {
        let Some(result) = row["event"].get_mut("result") else {
            continue;
        };
        let Some(structured) = result["structured"].as_object_mut() else {
            continue;
        };
        if structured.contains_key("duration_ms") {
            structured.insert("duration_ms".into(), json!("[duration]"));
            for part in result["content"]
                .as_array_mut()
                .expect("tool output contains content blocks")
            {
                if let Some(text) = part["text"].as_str() {
                    part["text"] = json!(
                        text.lines()
                            .map(|line| if line.starts_with("Duration: ") {
                                "Duration: [duration]"
                            } else {
                                line
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn read_edit_shell_and_finish() {
    let script = Script::new()
        .turn(Turn::new().tool_call("read-file", "read", json!({"path":"answer.txt"})))
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("read-file"))
                .expect(Matcher::contains_text("before"))
                .tool_call(
                    "edit-file",
                    "edit",
                    json!({"path":"answer.txt","old_string":"before","new_string":"after"}),
                ),
        )
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("edit-file"))
                .tool_call("verify", "shell", json!({"command":"cat answer.txt"})),
        )
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("verify"))
                .expect(Matcher::contains_text("Output:\nafter"))
                .text("Changed and verified."),
        );
    let tracker = Arc::new(FileStateTracker::new());
    let mut s = Scenario::start(
        script,
        vec![
            Arc::new(ReadTool::new(tracker.clone())),
            Arc::new(EditTool::new(tracker)),
            Arc::new(ShellTool::new()),
        ],
    );
    let file = s.files.0.join("work/answer.txt");
    std::fs::write(&file, "before\n").unwrap();
    s.agent
        .submit(&Item::text(Role::User, "Change the answer and verify it."))
        .unwrap();
    let run = s.agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.invocations.len(), 4);
    assert_eq!(run.operations.len(), 3);
    assert_eq!(std::fs::read_to_string(file).unwrap(), "after\n");
    let mut events = s.replay().await;
    normalize_duration(&mut events);
    assert_golden!("read_edit_shell", events);
}

#[tokio::test]
async fn interrupt_running_shell_and_continue() {
    use std::time::Duration;
    use verona_model::operation::OperationState;

    let script = Script::new()
        .turn(Turn::new().tool_call(
            "work",
            "shell",
            json!({
                "command": "echo working; touch ready; exec sleep 30",
            }),
        ))
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("work"))
                .expect(Matcher::contains_text("Cancelled before it finished"))
                .text("Stopped."),
        );
    let mut s = Scenario::start(script, vec![Arc::new(ShellTool::new())]);
    s.agent
        .submit(&Item::text(Role::User, "Start the job."))
        .unwrap();
    let steering = s.agent.steering();
    let ready = s.files.0.join("work/ready");
    let (run, _) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(s.agent.run(), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            steering.interrupt(Some("cancel-job".into())).await.unwrap()
        })
    })
    .await
    .unwrap();
    let run = run.unwrap();
    assert_eq!(run.stop, LoopStop::Interrupted);
    assert_eq!(
        s.agent
            .session()
            .state()
            .operations
            .get(run.operations[0])
            .unwrap()
            .state,
        OperationState::Cancelled
    );
    s.agent
        .submit(&Item::text(Role::User, "Confirm it stopped."))
        .unwrap();
    assert_eq!(s.agent.run().await.unwrap().stop, LoopStop::EndTurn);
    let mut events = s.replay().await;
    normalize_duration(&mut events);
    assert_golden!("interrupt_shell", events);
}

#[tokio::test]
async fn a_server_overload_retries_the_same_frozen_input() {
    use std::time::Duration;
    use verona_core::retry::{TransportAttempt, TransportOutcome};
    use verona_provider::error::{ErrorDetail, ProviderError};

    let script = Script::new()
        .turn(Turn::error(ProviderError::Overloaded {
            detail: ErrorDetail::new("busy"),
            retry_after: Some(Duration::ZERO),
        }))
        .turn(Turn::new().text("Available again."));
    let mut s = Scenario::start(script, vec![]);
    s.agent
        .submit(&Item::text(Role::User, "Check availability."))
        .unwrap();
    let run = s.agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    let [id] = run.invocations[..] else {
        panic!("expected a single logical invocation")
    };
    let sends = s.model.requests();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1]);
    let session = s.agent.session();
    let reader = session.reader();
    let record = session.state().invocations.get(id).unwrap();
    let attempts: Vec<TransportAttempt> = record
        .transport_attempts
        .iter()
        .map(|reference| serde_json::from_slice(&reader.object(*reference).unwrap().bytes).unwrap())
        .collect();
    let [first, second] = &attempts[..] else {
        panic!("expected both transport attempts")
    };
    assert_eq!((first.number, second.number), (1, 2));
    assert!(
        matches!(first.outcome, TransportOutcome::RetryScheduled { delay, .. } if delay.is_zero())
    );
    assert!(
        matches!(second.outcome, TransportOutcome::Succeeded { output_ref } if Some(output_ref) == record.output_ref)
    );
    let journal: Vec<_> = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap()
        .into_iter()
        .map(|event| event.kind.as_str().to_owned())
        .collect();
    let events = s.replay().await;
    assert_golden!(
        "overload_then_success",
        json!({"journal":journal, "transcript":events})
    );
}

#[tokio::test]
async fn closing_a_scope_replaces_its_acknowledgement_with_the_outcome() {
    use verona_core::session::EventDraft;
    use verona_model::apply::Payload;
    use verona_model::control::{ApprovalMode, ControlChange, DecisionKind};
    use verona_model::entry::EntryBody;
    use verona_model::refs::ActorRef;

    let script = Script::new()
        .turn(
            Turn::new()
                .expect(Matcher::declares_tool("scope_enter"))
                .tool_call(
                    "inspect",
                    "scope_enter",
                    json!({"goal":"Inspect the fixture","brief":"Inspect fixture"}),
                ),
        )
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("inspect"))
                .tool_call("read-evidence", "read", json!({"path":"evidence.txt"})),
        )
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("attempt-specific evidence"))
                .tool_call(
                    "report",
                    "scope_finish",
                    json!({"narrative":"Fixture verified"}),
                ),
        )
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("inspect"))
                .expect(Matcher::contains_text("Fixture verified"))
                .expect(Matcher::new(
                    "closed scope internals left the selected path",
                    |request| {
                        request
                            .items
                            .iter()
                            .flat_map(|item| item.item.tool_results())
                            .all(|r| r.call_id != "read-evidence")
                    },
                ))
                .text("Inspection complete."),
        );
    let mut s = Scenario::start(
        script,
        vec![Arc::new(ReadTool::new(Arc::new(FileStateTracker::new())))],
    );
    let session = s.agent.session_mut();
    session
        .commit(vec![EventDraft::new(
            session.next_id(),
            ActorRef::User,
            Payload::ControlChanged(ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode: ApprovalMode::AcceptAll,
            }),
        )])
        .unwrap();
    std::fs::write(
        s.files.0.join("work/evidence.txt"),
        "attempt-specific evidence\n",
    )
    .unwrap();
    s.agent
        .submit(&Item::text(Role::User, "Inspect the fixture in a scope."))
        .unwrap();
    let outcome = s.agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let state = s.agent.session().state();
    assert!(state.context.stack().unwrap().top().is_none());
    let results = state
        .context
        .head()
        .unwrap()
        .iter_rev()
        .filter(|entry| matches!(entry.body, EntryBody::ScopeResult { .. }))
        .count();
    assert_eq!(results, 1);
    let events = s.replay().await;
    assert!(
        events
            .iter()
            .any(|row| row["event"]["type"] == "scope_entered"
                && row["event"]["goal"] == "Inspect fixture")
    );
    assert_golden!("enter_and_finish", events);
}

mod interleavings;
