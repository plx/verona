//! The model of an agent whose file for Claude Code names it in short (#1371).

use super::child_setup::{DELEGATE, Project, Sent, Start, TASK, Wire};
use crate::{saved_catalog, web_search::configure};
use serde_json::{Value, json};
use verona_catalog::snapshot::{SNAPSHOT_CHANGED, SNAPSHOT_JSON};

/// Lets a session start children without asking.
const ALLOW: &str = "[[permissions.rules]]\neffect = 'allow'\ntool = { glob = 'child_*' }";
/// The user's organization keeps no data with Anthropic.
const ZERO: &str = r#"providers.anthropic.data_policy.retention="zero""#;
/// A model of the provider that Verona does not prefer.
const OPENAI: &str = "gpt-6.2-astra";
/// Why the newest Opus model cannot run under [`ZERO`].
const RULED_OUT: &str = "session override for role `child` on anthropic cannot serve it: \
     claude-opus-5-6 needs 30-day data retention";

/// A project whose session starts the agent `worker`, which has these lines in
/// its file.
async fn project(lines: &str) -> Project {
    let project = Project::new(json!({"task":TASK,"agent":"worker"}), vec![]).await;
    configure(&project.fixture, ALLOW);
    write(&project, lines);
    project
}

fn write(project: &Project, lines: &str) {
    let text = format!("---\nname: worker\ndescription: Work.\n{lines}---\nWork.");
    project.write(".claude/agents/worker.md", text);
}

/// Has a session with these arguments start the agent. Returns what [`ran`] does.
async fn run(project: &Project, arguments: &[&str]) -> Result<(Wire, String), String> {
    ran(project.send(Start::With(arguments), DELEGATE).await.1)
}

/// The provider and the model that the agent ran on, or why it did not run.
fn ran(sent: Vec<Sent>) -> Result<(Wire, String), String> {
    let (agent, session): (Vec<_>, Vec<_>) = sent.into_iter().partition(Sent::is_child);
    match &agent[..] {
        [] => {
            let results = session.last().expect("a request").results();
            Err(results.last().expect("a result").0.replace('\\', ""))
        }
        [request] => {
            let model = request.body["model"].as_str().expect("a model");
            Ok((request.wire, model.to_owned()))
        }
        _ => panic!("the agent sent {} requests", agent.len()),
    }
}

fn anthropic(model: &str) -> (Wire, String) {
    (Wire::Anthropic, model.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_name_is_the_newest_model_of_its_family_in_the_catalog_in_use() {
    let project = project("").await;
    for (name, expected) in [
        ("sonnet", "claude-sonnet-5-6"),
        ("opus", "claude-opus-5-6"),
        ("haiku", "claude-haiku-5-5"),
        ("fable", "claude-fable-5-2"),
    ] {
        write(&project, &format!("model: {name}\n"));
        assert_eq!(run(&project, &[]).await, Ok(anthropic(expected)), "{name}");
    }

    // A refresh brings a model that this Verona does not know, and says that
    // the newest one of another family is deprecated.
    let mut feed: Value = serde_json::from_str(SNAPSHOT_JSON).expect("bundled feed");
    let models = &mut feed["anthropic"]["models"];
    let mut newer = models["claude-sonnet-5-6"].clone();
    newer["id"] = json!("claude-sonnet-5-10");
    newer["release_date"] = json!("2027-01-02");
    models["claude-sonnet-5-10"] = newer;
    models["claude-opus-5-6"]["status"] = json!("deprecated");
    // Someone chose the model for this name by hand.
    models["claude-haiku-4-5"]["aliases"] = json!(["haiku"]);
    let home = project.fixture.root.join("home");
    saved_catalog::save(&home, &feed.to_string(), SNAPSHOT_CHANGED);
    for (name, expected) in [
        ("sonnet", "claude-sonnet-5-10"),
        ("opus", "claude-opus-5-5"),
        ("haiku", "claude-haiku-4-5"),
    ] {
        write(&project, &format!("model: {name}\n"));
        assert_eq!(run(&project, &[]).await, Ok(anthropic(expected)), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inherit_is_the_model_of_the_parent_and_no_model_is_the_one_of_the_child_role() {
    let project = project("model: inherit\n").await;
    let on_openai = Ok((Wire::OpenAi, OPENAI.to_owned()));
    assert_eq!(run(&project, &["--model", OPENAI]).await, on_openai);
    assert_eq!(run(&project, &[]).await, Ok(anthropic("claude-opus-5-6")));
    write(&project, "");
    let child = Ok(anthropic("claude-sonnet-5-6"));
    assert_eq!(run(&project, &["--model", OPENAI]).await, child);
}

#[tokio::test(flavor = "multi_thread")]
async fn inherit_takes_only_the_model_and_follows_the_current_data_policy() {
    let project = project("model: inherit\n").await;
    let (session, sent) = project.send(Start::Run, DELEGATE).await;
    for request in &sent {
        let effort = if request.is_child() {
            Value::Null
        } else {
            json!("high")
        };
        assert_eq!(request.body["output_config"]["effort"], effort);
    }
    assert_eq!(ran(sent), Ok(anthropic("claude-opus-5-6")));

    // The session keeps the policy that it recorded, and a new child does not.
    configure(&project.fixture, &format!("{ZERO}\n{ALLOW}"));
    let (_, sent) = project.send(Start::Resume(&session), DELEGATE).await;
    assert!(sent.iter().all(|r| r.body["model"] == "claude-opus-5-6"));
    let refused = ran(sent).unwrap_err();
    assert!(refused.contains(RULED_OUT), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_name_obeys_the_data_policy_like_a_full_id() {
    let project = project("").await;
    let approved = r#"providers.anthropic.data_policy.zero_retention_models=["claude-opus-5-6"]"#;
    for name in ["opus", "claude-opus-5-6"] {
        write(&project, &format!("model: {name}\n"));
        let refused = run(&project, &["-c", ZERO]).await.unwrap_err();
        assert!(refused.contains(RULED_OUT), "{name}: {refused}");
        let allowed = run(&project, &["-c", ZERO, "-c", approved]).await;
        assert_eq!(allowed, Ok(anthropic("claude-opus-5-6")), "{name}");
    }
    write(&project, "model: fable\n");
    let refused = run(&project, &["-c", ZERO]).await.unwrap_err();
    let reason = "claude-fable-5-2 needs 30-day data retention";
    assert!(refused.contains(reason), "{refused}");
    write(&project, "model: sonnet\n");
    let sonnet = Ok(anthropic("claude-sonnet-5-6"));
    assert_eq!(run(&project, &["-c", ZERO]).await, sonnet);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_name_never_runs_on_another_provider() {
    let mut project = project("").await;
    project.without_anthropic = true;
    for name in ["sonnet", "claude-sonnet-5-6"] {
        write(&project, &format!("model: {name}\n"));
        let refused = run(&project, &[]).await.unwrap_err();
        let reason = "session override for role `child` on anthropic cannot serve it: unavailable";
        assert!(refused.contains(reason), "{name}: {refused}");
    }
    // The role can use another provider, and so can the parent's model.
    for lines in ["", "model: inherit\n"] {
        write(&project, lines);
        let (wire, _) = run(&project, &[]).await.expect("an answer");
        assert_eq!(wire, Wire::OpenAi, "{lines}");
    }
}
