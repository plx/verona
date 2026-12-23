//! A child's recorded agent profile keeps its JSON (#775).

mod histories;

use super::{Policy, Profile, ProfileName};
use std::path::Path;
use verona_commands::agent::{Agent, AgentName};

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
