//! A child's recorded agent profile keeps its JSON (#775), and so does its
//! recorded preamble (#1330). The limit of a new child keeps a denial (#1328).

mod histories;

use super::{Policy, Profile, ProfileName, limit, publish, receive};
use crate::{
    r#loop::{AgentLoop, LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
    session::{EventDraft, Session, SessionEnv},
};
use serde_json::json;
use std::{path::Path, sync::Arc};
use verona_commands::agent::{Agent, AgentName};
use verona_model::{apply::Payload, message::MessageSent, refs::ActorRef, session::SessionChildOf};
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::Credentials;
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_testkit::scripted::{Script, ScriptedProvider};
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::Tool,
};

const DIGEST: &str = "blake3:0000000000000000000000000000000000000000000000000000000000000000";

fn stored(name: &str) -> String {
    format!(
        r#"{{"name":"{name}","prompt":"Limit the audit to observable facts.\n","reference":{{"id":"agents/auditor.md","digest":"{DIGEST}"}},"tools":["read"]}}"#
    )
}

#[test]
fn a_stored_profile_decodes_and_re_encodes_unchanged() {
    for name in ["auditor", "code-reviewer", "r\u{e9}sum\u{e9}"] {
        let json = stored(name);
        let profile: Profile = serde_json::from_str(&json).unwrap();
        assert_eq!(
            profile.name,
            ProfileName::Agent(AgentName::new(name).unwrap())
        );
        assert_eq!(serde_json::to_string(&profile).unwrap(), json);
    }
}

#[test]
fn a_stored_profile_with_an_empty_name_still_replays() {
    // Before #775 an embedder could register an agent named "" through
    // EngineBuilder::with_child_tools, and spawning it recorded this.
    let json = stored("");
    let profile: Profile = serde_json::from_str(&json).unwrap();
    assert_eq!(profile.name, ProfileName::Recorded(String::new()));
    assert_eq!(profile.name.as_str(), "");
    assert_eq!(serde_json::to_string(&profile).unwrap(), json);

    let policy = format!(r#"{{"profile":{json},"tools":["read"]}}"#);
    let decoded: Policy = serde_json::from_str(&policy).unwrap();
    assert_eq!(serde_json::to_string(&decoded).unwrap(), policy);
}

#[test]
fn a_stored_profile_with_a_control_character_in_its_name_still_replays() {
    // Before #1262 the name of an agent's file could hold one.
    let json = stored(r"auditor\u001b[2J");
    let profile: Profile = serde_json::from_str(&json).unwrap();
    let recorded = ProfileName::Recorded("auditor\u{1b}[2J".to_owned());
    assert_eq!(profile.name, recorded);
    assert_eq!(serde_json::to_string(&profile).unwrap(), json);
}

#[test]
fn a_new_profile_names_its_agent() {
    let agent = Agent::parse(
        Path::new("auditor.md"),
        "---\ndescription: Audits the task.\ntools: [read]\n---\nLimit the audit to observable facts.\n",
    )
    .unwrap();
    let profile = Profile::of(&agent);
    assert_eq!(profile.name, ProfileName::Agent(agent.name.clone()));
    assert_eq!(profile.prompt, agent.prompt);
    assert_eq!(profile.reference, agent.reference);
    assert_eq!(profile.tools, agent.metadata.tools);
}

/// The limit of a new child names the two tools for loading a deferred tool,
/// but none that the profile denies or that the host has under that name (#1328).
#[test]
fn a_limit_adds_only_the_loading_tools_that_the_agent_may_have() {
    let limited = |tools: &str| {
        let source = format!("---\ndescription: Audits.\n{tools}\n---\nAudit.");
        Agent::parse(Path::new("auditor.md"), &source).unwrap()
    };
    let recorded = |agent: &Agent, host: &ToolRegistry| -> Option<Vec<String>> {
        limit(agent, host).map(|tools| tools.into_iter().collect())
    };
    let list = |tools: &[&str]| Some(tools.iter().map(|t| (*t).to_owned()).collect());

    let mut host = ToolRegistry::new();
    let mut agent = limited("tools: [read]");
    let both = list(&["call_tool", "read", "tool_search"]);
    assert_eq!(recorded(&agent, &host), both);
    assert_eq!(recorded(&limited(""), &host), None);
    agent.denied_tools = ["tool_search".to_owned()].into();
    assert_eq!(recorded(&agent, &host), list(&["call_tool", "read"]));

    agent.denied_tools.clear();
    host.register(ToolOrigin::Builtin, Arc::new(OwnSearch))
        .unwrap();
    assert_eq!(recorded(&agent, &host), list(&["call_tool", "read"]));
}

/// A host's own tool with the name of an engine tool.
struct OwnSearch;
#[async_trait::async_trait]
impl Tool for OwnSearch {
    fn name(&self) -> &'static str {
        "tool_search"
    }
    fn description(&self) -> &'static str {
        "Searches something else."
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
    }
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object"})
    }
    async fn call(&self, _: &ToolContext, _: serde_json::Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text("found"))
    }
}

/// Before #1330, the preamble of a child with a tool list kept the guidance for
/// tools that the child did not have, and it had no way to load a tool.
#[test]
fn a_child_replays_a_preamble_from_before_its_guidance_followed_its_tools() {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    let mut parent = Session::create(env.clone()).unwrap();
    let mut child = Session::create(env).unwrap();
    let policy = json!({"verona_child_tools":{"tools":["update_plan"]}});
    let task = MessageSent {
        message_id: parent.next_id(),
        target_session_id: child.id(),
        target_attempt_id: None,
        in_reply_to: None,
        content_ref: parent.put_json(&policy).unwrap(),
    };
    let task = publish(&mut parent, task, None).unwrap();
    let link = SessionChildOf {
        parent_session_id: parent.id(),
        parent_attempt_id: None,
        cause: task.sent_by,
    };
    let link = Payload::SessionChildOf(link);
    child
        .commit(vec![EventDraft::new(
            child.next_id(),
            ActorRef::Harness,
            link,
        )])
        .unwrap();
    receive(&mut child, &task).unwrap();

    let mut tools = ToolRegistry::new();
    let plan = Arc::new(verona_tools_session::plan::PlanTool);
    tools.register(ToolOrigin::Builtin, plan).unwrap();
    let prompt = SystemPrompt { blocks: vec![] };
    let setup = LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(Script::new())),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble_with_deferred(&prompt, &tools, |_| true),
        tools: Arc::new(tools),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    }
    .with_scope_tools()
    .unwrap();
    let mut recorded = setup.preamble.clone();
    recorded.retain_tools(|name| name == "update_plan");
    assert_eq!(recorded.base.system.len(), 2);
    child.start_epoch(&recorded).unwrap();

    let child = AgentLoop::start(child, setup).unwrap();
    assert_eq!(child.setup.preamble, recorded);
    assert_eq!(
        child.setup.tools.names().collect::<Vec<_>>(),
        ["update_plan"]
    );
}
