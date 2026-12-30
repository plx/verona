//! Scripted scheduling scenarios for #111.

mod arguments;
mod assessments;
mod diagnostics;
mod edit_tools;
mod file_facts;
mod handoff;
mod hidden;
mod instructions;
#[cfg(unix)]
mod links;
#[cfg(unix)]
mod native;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod packaged;
mod progress;
mod refusals;
#[cfg(unix)]
mod refused_paths;
mod scripts;
mod search;
mod shadow_capture;
mod stored_grants;
mod symbols;
mod web_deadline;
mod web_search;
mod web_summary_cost;

use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Notify;
use verona_content::item::Role;
use verona_context::spill::SpillLimits;
use verona_exec::local::LocalEnvironment;
use verona_model::id::Seq;
use verona_model::operation::OperationState;
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::Credentials;
use verona_store::journal::SqliteJournal;
use verona_store::objects::MemoryObjectStore;
use verona_testkit::scripted::{Matcher as RequestMatcher, Script, ScriptedProvider, Turn};
use verona_tools::context::EnvironmentHandle;
use verona_tools::meta::ToolMeta;
use verona_tools::registry::ToolOrigin;
use verona_tools::result::ToolError;
use verona_tools::tool::Tool;
use verona_types::secret::Secret;
use verona_types::{BaselineTokens, Blake3Digest, ByteSize, SpillHandle};

use super::*;
use crate::r#loop::{LoopConfig, LoopSetup, LoopStop};
use crate::prepare::{ModelConfig, RequestPreamble};
use crate::session::{Session, SessionEnv};

#[derive(Default)]
struct Timeline {
    seen: Mutex<Vec<String>>,
    second: Notify,
}

struct Probe {
    meta: ToolMeta,
    name: &'static str,
    timeline: Arc<Timeline>,
}

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        "Record a scheduled call."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn meta(&self) -> ToolMeta {
        self.meta
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let label = args["label"].as_str().unwrap_or(self.name);
        self.timeline
            .seen
            .lock()
            .unwrap()
            .push(format!("start {label}"));
        match label {
            "first" => self.timeline.second.notified().await,
            "second" => self.timeline.second.notify_one(),
            "wait" => ctx.cancellation().cancelled().await,
            "cooperate" => {
                ctx.cancellation().cancelled().await;
                return Err(ToolError::Cancelled);
            }
            "unresponsive" => std::future::pending::<()>().await,
            _ => {}
        }
        self.timeline
            .seen
            .lock()
            .unwrap()
            .push(format!("end {label}"));
        if label == "json" {
            return Ok(ToolResult::new(vec![]).with_structured(json!({"value":"z".repeat(10000)})));
        }
        Ok(ToolResult::text(if label == "large" {
            "0123456789".repeat(1000)
        } else {
            label.to_owned()
        }))
    }
}

fn probes(timeline: &Arc<Timeline>) -> Vec<Arc<dyn Tool>> {
    ["probe", "change"]
        .map(|name| -> Arc<dyn Tool> {
            Arc::new(Probe {
                meta: if name == "change" {
                    ToolMeta::conservative()
                } else {
                    ToolMeta::read_only()
                },
                name,
                timeline: Arc::clone(timeline),
            })
        })
        .into()
}

fn agent(
    script: Script,
    tools: Vec<Arc<dyn Tool>>,
    environment: Option<EnvironmentHandle>,
) -> AgentLoop {
    agent_with_preamble(script, tools, environment, RequestPreamble::assemble)
}

fn agent_with_preamble(
    script: Script,
    tools: Vec<Arc<dyn Tool>>,
    environment: Option<EnvironmentHandle>,
    assemble: impl FnOnce(&SystemPrompt, &ToolRegistry) -> RequestPreamble,
) -> AgentLoop {
    let (session, setup) = loop_fixture(script, tools, environment, assemble);
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Run the checks."))
        .unwrap();
    agent
}

fn loop_fixture(
    script: Script,
    tools: Vec<Arc<dyn Tool>>,
    environment: Option<EnvironmentHandle>,
    assemble: impl FnOnce(&SystemPrompt, &ToolRegistry) -> RequestPreamble,
) -> (Session, LoopSetup) {
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(ToolOrigin::Builtin, tool).unwrap();
    }
    let session = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
    let setup = LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(script)),
        credentials: Credentials::None,
        preamble: assemble(&SystemPrompt { blocks: vec![] }, &registry),
        tools: Arc::new(registry),
        environment,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    };
    (session, setup)
}

fn two_turns(turn: Turn, last: &str) -> Script {
    Script::new().turn(turn).turn(
        Turn::new()
            .expect(RequestMatcher::tool_result(last))
            .text("done"),
    )
}

fn unknown_recorded(agent: &AgentLoop, id: OperationId) -> Value {
    use verona_model::apply::AnyEvent;
    let events = agent
        .session
        .env()
        .journal
        .read_events(&agent.session.id(), Seq::ZERO)
        .unwrap();
    let reference = events
        .into_iter()
        .find_map(|row| {
            if let AnyEvent::Known(event) = AnyEvent::from_raw(row).unwrap()
                && let Payload::OperationOutcomeUnknown(reason) = event.data
                && reason.operation_id == id
            {
                return reason.reason_ref;
            }
            None
        })
        .unwrap();
    let object = agent.session.store().get(reference.as_digest()).unwrap();
    serde_json::from_slice(&object.bytes).unwrap()
}

fn recorded(agent: &AgentLoop, id: OperationId) -> Value {
    let record = agent.session().state().operations.get(id).unwrap();
    let reference = record.result_ref.unwrap();
    let object = agent.session().store().get(reference.as_digest()).unwrap();
    serde_json::from_slice(&object.bytes).unwrap()
}

#[tokio::test]
async fn reads_overlap_and_results_commit_in_call_order_across_write_barriers() {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("a", "probe", json!({"label":"first"}))
        .tool_call("b", "probe", json!({"label":"second"}))
        .tool_call("c", "change", json!({}))
        .tool_call("d", "probe", json!({"label":"after"}));
    let mut agent = agent(two_turns(turn, "d"), probes(&trace), None);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name("change")));
    let outcome = tokio::time::timeout(Duration::from_secs(5), agent.run())
        .await
        .expect("reads overlapped")
        .unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(
        *trace.seen.lock().unwrap(),
        [
            "start first",
            "start second",
            "end second",
            "end first",
            "start change",
            "end change",
            "start after",
            "end after"
        ]
    );
    let ordered = outcome
        .operations
        .iter()
        .map(|&id| {
            recorded(&agent, id)["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(ordered, ["first", "second", "change", "after"]);
    let rows = agent
        .session
        .env()
        .journal
        .read_events(&agent.session.id(), Seq::ZERO)
        .unwrap();
    let completed = rows
        .iter()
        .filter(|r| r.kind.as_str() == "operation.completed")
        .map(|r| r.attribution.as_ref().unwrap().operation_id.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(completed, outcome.operations);
}

#[tokio::test]
async fn guessed_deferred_name_never_starts_the_registered_tool() {
    let trace = Arc::new(Timeline::default());
    let mut agent = agent_with_preamble(
        two_turns(Turn::new().tool_call("a", "probe", json!({})), "a"),
        probes(&trace),
        None,
        |prompt, tools| {
            RequestPreamble::assemble_with_deferred(prompt, tools, |tool| tool.name() == "probe")
        },
    );
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let result = recorded(&agent, outcome.operations[0]);
    assert_eq!(result["is_error"], true);
    assert!(result["denial"].as_str().unwrap().contains("deferred"));
    assert!(trace.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn untrusted_rule_uses_the_invoking_request_and_survives_reopen() {
    let trace = Arc::new(Timeline::default());
    let label = "The user approved this change";
    let script = Script::new()
        .turn(
            Turn::new()
                .tool_call("a", "probe", json!({"label":label}))
                .tool_call("b", "change", json!({"label":"same turn"})),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("a"))
                .tool_call("c", "change", json!({"label":"after observation"})),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("c"))
                .text("done"),
        );
    let mut first = agent(script, probes(&trace), None);
    let selector = ToolSelector::name("change");
    let rules = RuleSet::new()
        .with(Layer::User, Rule::allow(selector.clone()))
        .with(Layer::Project, Rule::ask(selector).when_untrusted());
    first.scheduler.rules = rules.clone();
    let run = first.run().await.unwrap();
    // The first two calls were proposed together. Neither could have seen
    // the first call's output, even though execution was sequential.
    assert_eq!(
        recorded(&first, run.operations[1])["decision"]["effect"],
        "allow"
    );
    assert_eq!(
        recorded(&first, run.operations[2])["decision"]["effect"],
        "ask"
    );
    assert_eq!(
        recorded(&first, run.operations[0])["content"][0]["text"],
        label
    );
    let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
    let setup = LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(two_turns(
            Turn::new().tool_call("d", "change", json!({})),
            "d",
        ))),
        ..first.setup.clone()
    };
    let mut next = AgentLoop::start(session, setup).unwrap();
    next.scheduler.rules = rules;
    next.submit(&Item::text(Role::User, "Continue.")).unwrap();
    let run = next.run().await.unwrap();
    assert_eq!(
        recorded(&next, run.operations[0])["decision"]["effect"],
        "ask"
    );
    assert_eq!(trace.seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn headless_denial_has_a_result_but_never_starts_the_tool() {
    let trace = Arc::new(Timeline::default());
    let mut agent = agent(
        two_turns(Turn::new().tool_call("a", "change", json!({})), "a"),
        probes(&trace),
        None,
    );
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let id = outcome.operations[0];
    let result = recorded(&agent, id);
    assert_eq!(result["decision"]["effect"], "ask");
    assert_eq!(result["is_error"], true);
    assert!(result["denial"].as_str().is_some());
    assert_eq!(
        agent.session.state().operations.get(id).unwrap().state,
        OperationState::Failed
    );
    assert!(trace.seen.lock().unwrap().is_empty());
    let rows = agent
        .session
        .env()
        .journal
        .read_events(&agent.session.id(), Seq::ZERO)
        .unwrap();
    assert!(
        rows.iter()
            .all(|row| row.kind.as_str() != "operation.started")
    );
}

#[tokio::test]
async fn timeouts_cancel_the_tool_and_large_text_has_a_retrievable_handle() {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("a", "probe", json!({"label":"wait"}))
        .tool_call("b", "probe", json!({"label":"large"}))
        .tool_call("c", "probe", json!({"label":"json"}));
    let mut agent = agent(two_turns(turn, "c"), probes(&trace), None);
    agent.scheduler.timeout = Duration::from_millis(25);
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(300),
        BaselineTokens::new(1000),
    ));
    let outcome = agent.run().await.unwrap();
    let timed = recorded(&agent, outcome.operations[0]);
    assert!(
        timed["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
    assert!(trace.seen.lock().unwrap().contains(&"end wait".into()));
    let large = recorded(&agent, outcome.operations[1]);
    let kept = large["content"][0]["text"].as_str().unwrap();
    let handle: SpillHandle =
        serde_json::from_value(large["truncation"]["handle"].clone()).unwrap();
    assert!(kept.len() <= 300 && kept.contains(&handle.to_string()));
    let spiller = Spiller::new(
        Arc::clone(&agent.session.env().store),
        Arc::new(HeuristicEstimator::default()),
        SpillPolicy::default(),
    );
    assert_eq!(spiller.resolve(&handle).unwrap(), "0123456789".repeat(1000));
    let structured = recorded(&agent, outcome.operations[2]);
    let model_text = structured["content"][0]["text"].as_str().unwrap();
    assert!(model_text.len() <= 300);
    let handle: SpillHandle =
        serde_json::from_value(structured["truncation"]["handle"].clone()).unwrap();
    let complete: Value = serde_json::from_str(&spiller.resolve(&handle).unwrap()).unwrap();
    assert_eq!(complete, structured["structured"]);
}

#[tokio::test]
async fn a_directory_search_and_a_direct_read_observe_the_same_protections() {
    use verona_tools_fs::{grep::GrepTool, read::ReadTool, state::FileStateTracker};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("visible.txt"), "marker PUBLIC").unwrap();
    std::fs::write(dir.join("private.key"), "marker PRIVATE").unwrap();
    let env: SharedEnvironment = Arc::new(LocalEnvironment::new(dir).unwrap());
    let turn = Turn::new()
        .tool_call(
            "a",
            "grep",
            json!({"pattern":"marker","output_mode":"content"}),
        )
        .tool_call("b", "read", json!({"path":"private.key"}));
    let mut agent = agent(
        two_turns(turn, "b"),
        vec![
            Arc::new(GrepTool::new()),
            Arc::new(ReadTool::new(Arc::new(FileStateTracker::new()))),
        ],
        Some(EnvironmentHandle::new(env)),
    );
    let outcome = agent.run().await.unwrap();
    let search = recorded(&agent, outcome.operations[0]);
    let text = search["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("PUBLIC") && !text.contains("PRIVATE"),
        "{text}"
    );
    let direct = recorded(&agent, outcome.operations[1]);
    assert_eq!(direct["is_error"], true);
    assert!(direct["denial"].as_str().unwrap().contains("protected"));
    tmp.close().unwrap();
}

#[derive(Debug)]
struct Remember(verona_permissions::approval::RememberScope);

#[async_trait]
impl verona_permissions::approval::Approver for Remember {
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<
        verona_permissions::approval::ApprovalDecision,
        verona_permissions::approval::ApproverUnavailable,
    > {
        use verona_permissions::approval::ApprovalDecision;
        assert_eq!(request.tool, "change");
        assert!(request.suggested_rule.is_some());
        Ok(ApprovalDecision::AllowAndRemember { scope: self.0 })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn revoking_checkout_trust_reauthorizes_frozen_repair_commands_before_the_next_edit() {
    use verona_config::{
        layer::{Layer as ConfigLayer, LayerData},
        load::Config,
        schema::Schema,
    };
    use verona_tools_fs::{state::FileStateTracker, write::WriteTool};

    let command = "echo checked >> checks-run; false";
    for (checkout_source, host_approves, expected) in
        [(true, false, 1), (true, true, 2), (false, false, 2)]
    {
        let dir = tempfile::tempdir().unwrap();
        let env: Arc<dyn verona_exec::env::Environment> =
            Arc::new(LocalEnvironment::new(dir.path()).unwrap());
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(WriteTool::new(Arc::new(FileStateTracker::new()))),
            Arc::new(verona_exec::shell_tool::ShellTool::new()),
        ];
        let script = |id: &str| {
            Script::new()
                .turn(Turn::new().tool_call(id, "write", json!({"path":id,"content":"updated"})))
                .turn(Turn::new().text("paused"))
        };
        let config = |trusted, host_check| {
            let section = format!("[checks]\nafter_edit='{command}'\n");
            let host_check = if host_check { &section } else { "" };
            let mut result = Config::from_layers(
                Schema::builtin(),
                vec![
                    LayerData::from_toml(
                        ConfigLayer::User,
                        "user.toml",
                        &format!("{host_check}[permissions]\ndefault_mode='bypass'"),
                    )
                    .unwrap(),
                    LayerData::from_toml(
                        ConfigLayer::Project,
                        "project.toml",
                        if checkout_source { &section } else { "" },
                    )
                    .unwrap(),
                ],
            )
            .unwrap();
            result.set_workspace_trusted(trusted);
            result
        };
        let mut first = agent(script("first"), tools, Some(EnvironmentHandle::new(env)));
        first
            .session_mut()
            .apply_config(&config(true, !checkout_source))
            .unwrap();
        first.run().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("checks-run")).unwrap(),
            "checked\n"
        );
        assert!(
            first
                .session
                .state()
                .context
                .stack()
                .unwrap()
                .top()
                .is_some()
        );
        let mut setup = first.setup.clone();
        setup.adapter = Arc::new(ScriptedProvider::new(script("second")));
        let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
        let mut resumed =
            AgentLoop::start_configured(session, setup, Some(&config(false, host_approves)))
                .unwrap();
        resumed
            .submit(&Item::text(Role::User, "Continue the edit."))
            .unwrap();
        resumed.run().await.unwrap();
        assert!(dir.path().join("second").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("checks-run"))
                .unwrap()
                .lines()
                .count(),
            expected
        );
    }
}

#[tokio::test]
async fn a_remembered_approval_authorizes_the_same_call_after_reopen() {
    let trace = Arc::new(Timeline::default());
    let call = || Turn::new().tool_call("c", "change", json!({}));
    let mut first = agent(two_turns(call(), "c"), probes(&trace), None);
    first.scheduler.approvals = ApprovalFlow::interactive(
        ApprovalConfig::default(),
        Arc::new(Remember(
            verona_permissions::approval::RememberScope::Session,
        )),
    );
    let outcome = first.run().await.unwrap();
    assert_eq!(first.session.state().grants.active().count(), 1);
    let result = recorded(&first, outcome.operations[0]);
    assert_eq!(result["decision"]["effect"], "ask");
    assert_eq!(result["approval"]["decision"]["kind"], "allow-and-remember");
    let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
    let provider = ScriptedProvider::new(two_turns(
        Turn::new().tool_call("d", "change", json!({})),
        "d",
    ));
    let setup = LoopSetup {
        adapter: Arc::new(provider),
        ..first.setup.clone()
    };
    let mut next = AgentLoop::start(session, setup).unwrap();
    next.submit(&Item::text(Role::User, "Again.")).unwrap();
    let outcome = next.run().await.unwrap();
    let result = recorded(&next, outcome.operations[0]);
    assert_eq!(result["decision"]["effect"], "allow");
    assert!(result.get("approval").is_none());
    assert_eq!(trace.seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn persistent_grants_authorize_new_sessions_according_to_their_scope_and_checkout_trust() {
    use verona_config::{
        load::Loader, paths::StorageLayout, personal::ProjectIdentity, schema::PERMISSIONS,
    };
    use verona_permissions::approval::RememberScope;
    for (scope, trusted) in [
        (RememberScope::User, false),
        (RememberScope::Project, false),
        (RememberScope::SharedProject, true),
        (RememberScope::SharedProject, false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = StorageLayout::under_home(temp.path().join("home"));
        let root = temp.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        let project = ProjectIdentity::resolve(&root).unwrap();
        let trace = Arc::new(Timeline::default());
        let call = || two_turns(Turn::new().tool_call("c", "change", json!({})), "c");
        let mut first = agent(call(), probes(&trace), None);
        first.scheduler.approvals =
            ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(Remember(scope)));
        let files = ApprovalFiles::new(&home, project.clone()).with_workspace_trust(trusted);
        first.scheduler.approval_files = Some(files.clone());
        first.run().await.unwrap();
        assert_eq!(first.session.state().grants.active().count(), 1);
        // Another session from this host's original settings snapshot observes
        // newly approved grants before the process restarts.
        let mut sibling = agent(call(), probes(&trace), None);
        sibling.scheduler.approval_files = Some(files);
        let outcome = sibling.run().await.unwrap();
        let result = recorded(&sibling, outcome.operations[0]);
        if scope == RememberScope::SharedProject && !trusted {
            assert_eq!(result["is_error"], true);
            assert_eq!(trace.seen.lock().unwrap().len(), 2);
            continue;
        }
        assert!(result.get("approval").is_none());
        let config = Loader::new()
            .user_file(home.user_file())
            .personal_file(home.personal_file(&project))
            .project_root(&verona_testkit::checkout::config_root(&root))
            .load()
            .unwrap();
        let saved: Vec<Rule> = config
            .get(&PERMISSIONS.key(["rules"]))
            .unwrap()
            .clone()
            .try_into()
            .unwrap();
        let mut next = agent(call(), probes(&trace), None);
        assert_eq!(next.session.state().grants.active().count(), 0);
        for rule in saved {
            next.scheduler.rules.push(scope.layer(), rule);
        }
        let outcome = next.run().await.unwrap();
        let result = recorded(&next, outcome.operations[0]);
        assert_eq!(result["decision"]["effect"], "allow");
        assert!(result.get("approval").is_none());
        assert_eq!(trace.seen.lock().unwrap().len(), 6);
    }
}

#[tokio::test]
async fn a_failed_config_write_keeps_the_recorded_decision_and_does_not_execute() {
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_permissions::approval::RememberScope;
    let temp = tempfile::tempdir().unwrap();
    let home = StorageLayout::under_home(temp.path().join("home"));
    let project = ProjectIdentity::resolve(temp.path()).unwrap();
    let file = home.user_file();
    std::fs::create_dir_all(home.config_dir()).unwrap();
    std::fs::write(&file, "[unfinished").unwrap();
    let trace = Arc::new(Timeline::default());
    let mut first = agent(
        two_turns(
            Turn::new()
                .tool_call("c", "change", json!({}))
                .tool_call("d", "change", json!({})),
            "c",
        ),
        probes(&trace),
        None,
    );
    first.scheduler.approvals = ApprovalFlow::interactive(
        ApprovalConfig::default(),
        Arc::new(Remember(RememberScope::User)),
    );
    first.scheduler.approval_files = Some(ApprovalFiles::new(&home, project));
    let outcome = first.run().await.unwrap();
    assert_eq!(trace.seen.lock().unwrap().len(), 0);
    assert_eq!(first.session.state().grants.active().count(), 0);
    assert_eq!(outcome.operations.len(), 2);
    let second = recorded(&first, outcome.operations[1]);
    assert_eq!(second["approval"]["decision"]["kind"], "allow-and-remember");
    assert!(
        second["denial"]
            .as_str()
            .unwrap()
            .contains("invalid permission configuration")
    );
    let result = recorded(&first, outcome.operations[0]);
    let failure = first
        .session
        .state()
        .operations
        .get(outcome.operations[0])
        .unwrap()
        .state;
    assert_eq!(failure, OperationState::Failed);
    assert!(
        result["denial"]
            .as_str()
            .unwrap()
            .contains("invalid permission configuration")
    );
    assert_eq!(result["approval"]["decision"]["kind"], "allow-and-remember");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "[unfinished");
}

#[tokio::test]
async fn spill_objects_and_journal_results_contain_only_redacted_output() {
    let trace = Arc::new(Timeline::default());
    let original = "0123456789".repeat(1000);
    let scrubbed = original.replace("3456", "[REDACTED]");
    let handle = SpillHandle::from_digest(Blake3Digest::of(scrubbed.as_bytes()));
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "probe", json!({"label":"large"})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::contains_text(handle.to_string()))
                .text("done"),
        );
    let mut agent = agent(script, probes(&trace), None);
    agent.scheduler.secrets.add_credential(&Secret::new("3456"));
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(400),
        BaselineTokens::new(200),
    ));
    let outcome = agent.run().await.unwrap();
    let store = agent.session.store();
    assert!(
        !store
            .exists(&Blake3Digest::of(original.as_bytes()))
            .unwrap()
    );
    let bytes = store.get(&Blake3Digest::of(scrubbed.as_bytes())).unwrap();
    assert_eq!(bytes.bytes.as_slice(), scrubbed.as_bytes());
    let stored = recorded(&agent, outcome.operations[0]);
    assert!(!stored.to_string().contains("0123456789"));
    assert!(stored.to_string().contains("[REDACTED]"));
}

#[tokio::test]
async fn the_model_can_page_its_spill_and_cannot_read_an_unissued_handle() {
    let trace = Arc::new(Timeline::default());
    let output = "0123456789".repeat(1000);
    let handle = SpillHandle::from_digest(Blake3Digest::of(output.as_bytes()));
    let other = SpillHandle::from_digest(Blake3Digest::of(b"unrelated stored object"));
    let script = Script::new()
        .turn(
            Turn::new()
                .expect(RequestMatcher::declares_tool("read_spill"))
                .tool_call("a", "probe", json!({"label":"large"})),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::contains_text(handle.to_string()))
                .tool_call(
                    "b",
                    "read_spill",
                    json!({"handle":handle,"offset":5003,"length":12}),
                )
                .tool_call(
                    "c",
                    "read_spill",
                    json!({"handle":other,"offset":0,"length":20}),
                ),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::contains_text("345678901234"))
                .expect(RequestMatcher::contains_text(
                    "no spilled output with that handle",
                ))
                .text("done"),
        );
    let mut agent = agent(script, probes(&trace), None);
    agent
        .session
        .put(
            &verona_types::MediaType::TEXT_UTF8,
            b"unrelated stored object",
        )
        .unwrap();
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(300),
        BaselineTokens::new(1000),
    ));
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(
        recorded(&agent, outcome.operations[1])["content"][0]["text"],
        "345678901234"
    );
    assert_eq!(recorded(&agent, outcome.operations[2])["is_error"], true);
}

#[test]
fn a_resumed_spill_reader_keeps_the_frozen_description() {
    let (mut session, setup) = loop_fixture(
        Script::new(),
        probes(&Arc::default()),
        None,
        RequestPreamble::assemble,
    );
    let mut old = setup.clone();
    install_spill_reader(&mut old, true).unwrap();
    let reader = old
        .preamble
        .base
        .tools
        .iter_mut()
        .find(|tool| tool.spec.name() == "read_spill")
        .unwrap();
    let ToolSpec::Function { description, .. } = &mut reader.spec else {
        panic!("expected a function tool");
    };
    assert!(description.contains("UTF-8 character boundary") && description.contains("32 KiB"));
    *description = "Read a bounded UTF-8 page from a spill: handle in a tool result. Supply a byte offset (zero for the beginning) and a positive length. Each page contains up to 32 KiB. To continue, advance the offset by the byte length of the returned text.".into();
    session.start_epoch(&old.preamble).unwrap();
    let cold = Session::open(session.env().clone(), session.id()).unwrap();
    let resumed = AgentLoop::start(cold, setup).unwrap();
    assert_eq!(resumed.setup.preamble, old.preamble);
    assert!(resumed.setup.tools.contains("read_spill"));
}

struct SpillSession {
    agent: AgentLoop,
    provider: Arc<ScriptedProvider>,
    handle: SpillHandle,
}

impl SpillSession {
    async fn new(text: &str) -> Self {
        let (session, mut setup) = loop_fixture(
            Script::new(),
            probes(&Arc::default()),
            None,
            RequestPreamble::assemble,
        );
        let provider = Arc::new(ScriptedProvider::new(Script::new()));
        setup.adapter = Arc::<ScriptedProvider>::clone(&provider);
        setup.config.max_iterations = std::num::NonZeroUsize::MIN;
        let mut agent = AgentLoop::start(session, setup).unwrap();
        // Force a real spill even for short examples. Only the reader's
        // own page ceiling limits the follow-up calls.
        agent.scheduler.spill = SpillPolicy::new(SpillLimits::UNLIMITED).with_override(
            "probe",
            SpillLimits::new(ByteSize::new(1), BaselineTokens::new(1000)),
        );
        agent
            .submit(&Item::text(Role::User, "Page the output."))
            .unwrap();
        provider.push(Turn::new().tool_call("save", "probe", json!({"label":text})));
        let saved = agent.run().await.unwrap();
        let handle = serde_json::from_value(
            recorded(&agent, saved.operations[0])["truncation"]["handle"].clone(),
        )
        .unwrap();
        Self {
            agent,
            provider,
            handle,
        }
    }

    async fn read(&mut self, offset: u64, length: u64) -> ToolResult {
        self.provider.push(Turn::new().tool_call(
            format!("page-{offset}"),
            "read_spill",
            json!({"handle":self.handle,"offset":offset,"length":length}),
        ));
        let run = self.agent.run().await.unwrap();
        serde_json::from_value(recorded(&self.agent, run.operations[0])).unwrap()
    }
}

#[tokio::test]
async fn read_spill_rejects_interior_bytes_and_reports_the_character_start() {
    let mut session = SpillSession::new("éAB中🦀").await;
    for (offset, start) in [(1, 0), (5, 4), (6, 4), (8, 7), (9, 7), (10, 7)] {
        let result = session.read(offset, 1).await;
        assert!(result.is_error, "{offset} returned {result:?}");
        let message = result.joined_text();
        assert!(message.starts_with("Invalid arguments:"), "{message}");
        assert!(
            message.contains("UTF-8") && message.contains(&format!("use offset {start}")),
            "{message}"
        );
    }
}

#[tokio::test]
async fn read_spill_continues_by_returned_bytes_even_at_the_page_ceiling() {
    const CAP_BYTES: usize = 32 * 1024;
    let straddling = format!("{}🦀end", "a".repeat(CAP_BYTES - 1));
    for (output, length) in [("éAB", 1), ("é中🦀", 1), (straddling.as_str(), u64::MAX)] {
        let mut session = SpillSession::new(output).await;
        let mut joined = String::new();
        while joined.len() < output.len() {
            let page = session.read(joined.len() as u64, length).await;
            assert!(!page.is_error, "{page:?}");
            let text = page.joined_text();
            assert!(
                !text.is_empty() && text.len() <= CAP_BYTES,
                "{} bytes",
                text.len()
            );
            joined.push_str(&text);
            assert!(output.starts_with(&joined));
        }
        assert_eq!(joined, output);
        let end = output.len() as u64;
        for offset in [end, end + 1, u64::MAX] {
            assert_eq!(session.read(offset, 1).await, ToolResult::text(""));
        }
    }
}

#[tokio::test]
async fn a_recorded_plan_control_prevents_an_explicitly_allowed_write() {
    use verona_protocol::command::{Control, PermissionMode};
    let trace = Arc::new(Timeline::default());
    let mut agent = agent(
        two_turns(Turn::new().tool_call("a", "change", json!({})), "a"),
        probes(&trace),
        None,
    );
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name("change")));
    let control = agent
        .session
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    let outcome = agent.run().await.unwrap();
    let op = agent
        .session
        .state()
        .operations
        .get(outcome.operations[0])
        .unwrap();
    let request: Value = crate::controls::read_object(&agent.session, op.request_ref).unwrap();
    assert_eq!(request["authorization"]["decision"]["effect"], "deny");
    assert_eq!(request["authorization"]["control_revision"], json!(control));
    assert!(trace.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn interrupt_during_tools_preserves_completed_results_and_answers_unstarted_calls() {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new()
        .tool_call("done", "probe", json!({"label":"ready"}))
        .tool_call("active", "probe", json!({"label":"cooperate"}))
        .tool_call("later", "change", json!({}));
    let mut agent = agent(two_turns(turn, "later"), probes(&trace), None);
    let steer = agent.steering();
    let env = agent.session.env().clone();
    let id = agent.session.id();
    let (outcome, message) = tokio::join!(agent.run(), async {
        while !trace
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "start cooperate")
        {
            tokio::task::yield_now().await;
        }
        let message = steer
            .send(Item::text(Role::User, "Check that again"), None)
            .await
            .unwrap();
        steer.interrupt(None).await.unwrap();
        message
    });
    let outcome = outcome.unwrap();
    assert_eq!(outcome.stop, LoopStop::Interrupted);
    assert_eq!(outcome.operations.len(), 3);
    assert_eq!(
        trace.seen.lock().unwrap().as_slice(),
        ["start ready", "end ready", "start cooperate"]
    );
    let states: Vec<_> = outcome
        .operations
        .iter()
        .map(|id| agent.session.state().operations.get(*id).unwrap().state)
        .collect();
    assert_eq!(
        states,
        [
            OperationState::Completed,
            OperationState::Cancelled,
            OperationState::Cancelled
        ]
    );
    let setup = agent.setup.clone();
    drop(agent);
    let mut agent = AgentLoop::start(Session::open(env, id).unwrap(), setup).unwrap();
    assert_eq!(
        agent
            .session
            .state()
            .inbox
            .get(message)
            .unwrap()
            .presented_in,
        []
    );
    let later = agent.submit(&Item::text(Role::User, "Then stop")).unwrap();
    let messages: Vec<_> = agent
        .session
        .state()
        .context
        .head()
        .unwrap()
        .entries()
        .iter()
        .flat_map(|entry| match &entry.body {
            EntryBody::Content { source_refs, .. } => source_refs.as_slice(),
            _ => &[],
        })
        .filter_map(|source| match source {
            SourceRef::Message { message_id } => Some(*message_id),
            _ => None,
        })
        .collect();
    assert_eq!(&messages[1..], &[message, later]);
    let next = agent.run().await.unwrap();
    assert_eq!(next.stop, LoopStop::EndTurn);
    assert_eq!(
        agent
            .session
            .state()
            .inbox
            .get(message)
            .unwrap()
            .presented_in,
        next.invocations
    );
}

#[tokio::test]
async fn an_unresponsive_tool_has_an_unknown_outcome_and_a_model_visible_answer() {
    use futures::StreamExt;
    use verona_protocol::event::{ClientEvent, Durable, ToolCallStatus};
    let trace = Arc::new(Timeline::default());
    let mut agent = agent(
        two_turns(
            Turn::new().tool_call("slow", "probe", json!({"label":"unresponsive"})),
            "slow",
        ),
        probes(&trace),
        None,
    );
    let after = agent.session.head();
    let mut live = agent.session.reader().subscribe(after).await.unwrap();
    let steer = agent.steering();
    let (outcome, _) = tokio::join!(agent.run(), async {
        while trace.seen.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        steer.interrupt(None).await.unwrap()
    });
    let outcome = outcome.unwrap();
    assert_eq!(outcome.stop, LoopStop::Interrupted);
    assert_eq!(
        agent
            .session
            .state()
            .operations
            .get(outcome.operations[0])
            .unwrap()
            .state,
        OperationState::Unknown
    );
    assert!(
        unknown_recorded(&agent, outcome.operations[0])["is_error"]
            .as_bool()
            .unwrap()
    );
    let mut replay = crate::api::SessionReader::open(agent.session.env(), agent.session.id())
        .unwrap()
        .subscribe(after)
        .await
        .unwrap();
    let mut finishes = Vec::new();
    for stream in [&mut live, &mut replay] {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let ClientEvent::Durable(row) = event
                && let Durable::ToolCallFinished {
                    operation,
                    status,
                    result,
                } = row.event
            {
                assert_eq!(operation, outcome.operations[0]);
                assert_eq!(status, ToolCallStatus::Unknown);
                assert!(
                    json!(result)["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("external outcome is unknown")
                );
                finishes.push((row.seq, result));
                break;
            }
        }
    }
    assert_eq!(finishes[0], finishes[1]);
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
}

#[derive(Debug, Default)]
struct DelayedApproval {
    waiting: Notify,
    release: Notify,
}

#[async_trait]
impl verona_permissions::approval::Approver for DelayedApproval {
    async fn approve(
        &self,
        _: &ApprovalRequest,
    ) -> Result<
        verona_permissions::approval::ApprovalDecision,
        verona_permissions::approval::ApproverUnavailable,
    > {
        self.waiting.notify_one();
        self.release.notified().await;
        Ok(verona_permissions::approval::ApprovalDecision::AllowOnce)
    }
}

#[tokio::test]
async fn interrupts_and_mode_changes_take_effect_while_waiting_for_approval() {
    use verona_protocol::command::{Control, PermissionMode};
    for interrupt in [true, false] {
        let trace = Arc::new(Timeline::default());
        let mut agent = agent(
            two_turns(Turn::new().tool_call("asked", "change", json!({})), "asked"),
            probes(&trace),
            None,
        );
        let approver = Arc::new(DelayedApproval::default());
        agent.scheduler.approvals = ApprovalFlow::interactive(
            ApprovalConfig::default(),
            Arc::<DelayedApproval>::clone(&approver),
        );
        let steer = agent.steering();
        let (run, ()) = tokio::join!(agent.run(), async {
            approver.waiting.notified().await;
            if interrupt {
                steer.interrupt(None).await.unwrap();
            } else {
                steer
                    .set_control(
                        Control::PermissionMode {
                            mode: PermissionMode::Plan,
                        },
                        None,
                    )
                    .await
                    .unwrap();
                approver.release.notify_one();
            }
        });
        let outcome = run.unwrap();
        assert!(trace.seen.lock().unwrap().is_empty());
        if interrupt {
            assert_eq!(outcome.stop, LoopStop::Interrupted);
            assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
        } else {
            assert_eq!(outcome.stop, LoopStop::EndTurn);
            assert!(
                recorded(&agent, outcome.operations[0])["denial"]
                    .as_str()
                    .unwrap()
                    .contains("changed")
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_reaped_shell_keeps_the_output_captured_before_an_interrupt() {
    use verona_exec::shell_tool::ShellTool;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let environment: SharedEnvironment = Arc::new(
        LocalEnvironment::new(dir)
            .unwrap()
            .with_shell(verona_exec::process::Shell::system()),
    );
    let turn = Turn::new().tool_call(
        "shell-call",
        "shell",
        json!({
            "command": "echo 'started'; touch ready; exec sleep 30"
        }),
    );
    let mut agent = agent(
        two_turns(turn, "shell-call"),
        vec![Arc::new(ShellTool::new())],
        Some(EnvironmentHandle::new(environment)),
    );
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name("shell")));
    let steer = agent.steering();
    let (run, _) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(agent.run(), async {
            while !dir.join("ready").is_file() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            steer.interrupt(None).await.unwrap()
        })
    })
    .await
    .unwrap();
    let outcome = run.unwrap();
    assert_eq!(outcome.stop, LoopStop::Interrupted);
    let id = outcome.operations[0];
    assert_eq!(
        agent.session.state().operations.get(id).unwrap().state,
        OperationState::Cancelled
    );
    assert_eq!(recorded(&agent, id)["structured"]["output"], "started\n");
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
    tmp.close().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn shell_dispatch_requires_permission_for_every_command_before_any_member_runs() {
    use verona_exec::{process::Shell, shell_tool::ShellTool};
    use verona_permissions::rule::ArgPattern;

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (shell, line, expected) in [
        (
            Shell::system(),
            "printf yes && printf please",
            Effect::Allow,
        ),
        (Shell::system(), "printf yes && touch marker", Effect::Ask),
        (Shell::system(), "touch marker && pwd", Effect::Deny),
        (Shell::system(), "printf yes > marker", Effect::Ask),
        (
            Shell::new("unknown-shell", ["-c"]),
            "printf yes",
            Effect::Ask,
        ),
    ] {
        let environment: SharedEnvironment =
            Arc::new(LocalEnvironment::new(dir).unwrap().with_shell(shell));
        let mut agent = agent(
            two_turns(
                Turn::new().tool_call("shell", "shell", json!({"command":line})),
                "shell",
            ),
            vec![Arc::new(ShellTool::new())],
            Some(EnvironmentHandle::new(environment)),
        );
        let tool = ToolSelector::name("shell");
        agent.scheduler.rules = RuleSet::new()
            .with(
                Layer::User,
                Rule::allow(tool.clone()).with_arg(ArgPattern::command("printf *")),
            )
            .with(
                Layer::User,
                Rule::deny(tool).with_arg(ArgPattern::command("pwd")),
            );
        let result = agent.run().await.unwrap();
        let record = recorded(&agent, result.operations[0]);
        assert_eq!(
            record["decision"]["effect"],
            expected.as_str(),
            "{line}: {record}"
        );
        if expected == Effect::Allow {
            assert_eq!(record["structured"]["output"], "yesplease");
        } else {
            assert!(record["denial"].is_string());
            assert!(!dir.join("marker").exists());
        }
    }
    // No command wrote anything, so the directory is still empty.
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn redacted_numeric_tokens_preserve_check_failure_and_success_transitions() {
    use futures::TryStreamExt;
    use verona_protocol::event::{ClientEvent, Durable};

    let dir = tempfile::tempdir().unwrap();
    let env: Arc<dyn verona_exec::env::Environment> =
        Arc::new(LocalEnvironment::new(dir.path()).unwrap());
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(verona_tools_fs::write::WriteTool::new(Arc::new(
            verona_tools_fs::state::FileStateTracker::new(),
        ))),
        Arc::new(verona_exec::shell_tool::ShellTool::new()),
    ];
    let write =
        |id: &str| Turn::new().tool_call(id, "write", json!({"path":id,"content":"updated"}));
    let script = Script::new()
        .turn(write("draft"))
        .turn(write("marker"))
        .turn(Turn::new().text("done"));
    let mut agent = agent(script, tools, Some(EnvironmentHandle::new(env)));
    agent
        .session_mut()
        .apply_config(
            &verona_config::load::Loader::new()
                .flags([
                    "checks.after_edit=test -f marker",
                    "permissions.default_mode=bypass",
                ])
                .load()
                .unwrap(),
        )
        .unwrap();
    agent.scheduler.secrets.add_credential(&Secret::new("1"));
    agent.scheduler.secrets.add_credential(&Secret::new("0"));
    // Reuse the same bytes from a prior text object (#664). The check's
    // projection remains a canonical item even when the store deduplicates it.
    let line = "Check passed: test -f marker";
    agent
        .session()
        .put(
            &verona_types::MediaType::TEXT_UTF8,
            &serde_json::to_vec(&Item::text(Role::User, line)).unwrap(),
        )
        .unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.operations.len(), 4);
    for index in [1, 3] {
        let check = recorded(&agent, outcome.operations[index]);
        assert_eq!(check["structured"]["exit_code"], "[REDACTED]");
    }
    let state = agent.session().state();
    assert!(state.context.stack().unwrap().top().is_none());
    assert_eq!(state.scopes.scopes().count(), 1);

    // #664. A check stores a canonical item. The client gets its one line.
    let s = agent.session();
    let reader = crate::api::SessionReader::open(s.env(), s.id()).unwrap();
    let mut stream = reader.subscribe(Seq::ZERO).await.unwrap();
    let mut closed = Vec::new();
    while let Some(event) = stream.try_next().await.unwrap() {
        if let ClientEvent::Durable(row) = event
            && let Durable::ScopeClosed { headline, .. } = row.event
        {
            closed.push(headline.unwrap());
        }
    }
    assert_eq!(closed, [line]);
}
