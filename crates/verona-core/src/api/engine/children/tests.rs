//! A child's recorded agent profile keeps its JSON (#775), and so does its
//! recorded preamble (#1330).

mod histories;

use super::{Policy, Profile, ProfileName, publish, receive};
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
use verona_tools::registry::{ToolOrigin, ToolRegistry};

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
