//! A recorded session cannot control the terminal that shows it (#1262).

use super::{diffs::session, *};
use crate::hostile::{NAME, SHOWN, printed};
use serde_json::json;
use verona_core::roles::RecordedResolution;
use verona_model::{
    invocation::{InvocationProgress, InvocationProgressed},
    revision::{Trigger, TriggerKind},
    session::{ProjectBasis, SessionProjectAssigned, SessionRenamed},
    transition::{Append, append},
};
use verona_protocol::command::Control;
use verona_types::escape::Escaped;

fn record(writer: &mut Session, payload: Payload) {
    let event = EventDraft::new(writer.next_id(), ActorRef::Harness, payload);
    writer.commit(vec![event]).expect("record the event");
}

/// Records an answered call whose role, provider, model and request hold
/// `name`, and whose source map holds [`NAME`]. Returns its id.
fn answered(writer: &mut Session, name: &str) -> String {
    let resolution = RecordedResolution {
        role: name.into(),
        served_by: name.into(),
        provider: name.into(),
        model: name.into(),
        settings: verona_roles::prefs::Settings::default(),
        trace_ref: writer.put_json(&json!([])).expect("store the trace"),
    };
    let body = json!({"model": name}).to_string();
    let sources = json!([{"pointer": NAME, "source": NAME}]);
    let sources = writer.put_json(&sources).expect("store the source map");
    let mut input = diffs::input(writer, body.as_bytes(), Some(sources));
    input.adapter_id = name.into();
    let resolution = writer.put_json(&resolution).expect("store the role");
    input.model_config_ref = writer
        .put_json(&json!({"model": name, "role_resolution_ref": resolution}))
        .expect("store the model settings");
    let invocation_id = input.invocation_id;
    let output_ref = writer
        .put_json(&json!({"started": true, "model": name, "usage": {"input_tokens": 8}}))
        .expect("store the output");
    record(writer, Payload::InvocationPrepared(input));
    let progress = InvocationProgress::OutputReceived { output_ref };
    record(
        writer,
        Payload::InvocationCompleted(InvocationProgressed {
            invocation_id,
            progress,
        }),
    );
    invocation_id.to_string()
}

/// Records a context change that `name` triggered.
fn triggered(writer: &mut Session, name: &str) {
    let mut change = append(
        writer.state(),
        Append {
            expected_head: writer.state().head_revision_id,
            revision_id: writer.next_id(),
            added: vec![diffs::content(writer, writer.next_id())],
            defined_by: writer.event_ref(writer.next_id()),
        },
    )
    .expect("append to the context");
    change.trigger = Some(Trigger {
        kind: TriggerKind::from(name.to_owned()),
        evidence: vec![],
    });
    diffs::commit(writer, change);
}

/// The ids of a session whose recorded names and texts are all [`NAME`], and of
/// its two calls. The first call is an ordinary one, apart from its source map.
struct Recorded {
    session: String,
    first: String,
    second: String,
}

/// The stored result of the session's scope. No request can carry an item with
/// this role, and the error names it.
fn stored_result() -> String {
    json!({"role": NAME}).to_string()
}

fn recorded(fixture: &Fixture) -> Recorded {
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut writer = session(&store);
    let title = NAME.to_owned();
    record(
        &mut writer,
        Payload::SessionRenamed(SessionRenamed { title }),
    );
    record(
        &mut writer,
        Payload::SessionProjectAssigned(SessionProjectAssigned {
            project_id: "fixture".into(),
            basis: ProjectBasis::Declared,
            working_directory: serde_json::from_value(json!(NAME)).unwrap(),
            source: None,
        }),
    );
    writer
        .set_control(Control::Role { role: NAME.into() })
        .unwrap();
    writer
        .set_control(Control::ModelOverride {
            role: NAME.into(),
            provider: NAME.into(),
            model: NAME.into(),
            effort: None,
        })
        .unwrap();
    writer
        .receive_user_message(&Item::text(Role::User, NAME))
        .unwrap();
    let scope = enter(&mut writer, NAME);
    let mut result = outcome(&writer, scope, writer.event_ref(writer.next_id()));
    let text = |text: &str| writer.put(&MediaType::TEXT_UTF8, text.as_bytes()).unwrap();
    result.narrative_ref = Some(text(NAME));
    result.projections[0].content_ref = Some(text(&stored_result()));
    result.projections[0].rung = Rung::new(NAME);
    finish_outcome(&mut writer, result);
    triggered(&mut writer, NAME);
    Recorded {
        first: answered(&mut writer, "plain"),
        second: answered(&mut writer, NAME),
        session: writer.id().to_string(),
    }
}

/// Runs a read-only command and returns its output, which is safe to print.
fn shown(fixture: &Fixture, command: &str, args: &[&str]) -> String {
    let out = fixture.command(command, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    printed(out.stdout)
}

#[test]
fn each_view_shows_recorded_text_on_the_row_that_it_belongs_to() {
    let fixture = Fixture::new();
    let Recorded {
        session,
        first,
        second,
    } = recorded(&fixture);
    let diff = ["diff", "invocations", &first, &second];
    let quoted = Escaped::line(json!(NAME)).to_string();
    let result = format!("{{\"role\":{quoted}}}");
    for (command, args, rows) in [
        (
            "sessions",
            &["list"][..],
            vec![format!("{session}  active  {SHOWN}\n")],
        ),
        (
            "sessions",
            &["show", &session],
            vec![
                format!("{session}  active  {SHOWN}\n"),
                format!("\nDirectory {SHOWN}\n"),
            ],
        ),
        (
            "usage",
            &[],
            vec![
                format!("\nRole {SHOWN}\t1\t8\t"),
                format!("\nProvider {SHOWN}\t1\t8\t"),
                format!("\n  Model {SHOWN}\t1\t8\t"),
            ],
        ),
        (
            "inspect",
            &["context"],
            vec![
                format!("unknown variant `{SHOWN}`"),
                format!("\"text\":{quoted}"),
                format!("\n  {result}\n"),
            ],
        ),
        (
            "inspect",
            &["scopes"],
            vec![
                format!("  {SHOWN}\n  Completed\n  Outcome "),
                format!("  {SHOWN}\n    {SHOWN}  prj_"),
                format!("  {result}\n"),
            ],
        ),
        (
            "inspect",
            &["settings"],
            vec![
                format!("\nRole  {SHOWN}\n"),
                format!("\n  {SHOWN}  {SHOWN}/{SHOWN}\n"),
            ],
        ),
        (
            "inspect",
            &["transitions"],
            vec![format!("\n  Trigger {SHOWN}\n")],
        ),
        (
            "inspect",
            &["invocation", &first],
            vec![format!("\n  {SHOWN}  {SHOWN}\n")],
        ),
        (
            "inspect",
            &diff,
            vec![format!("\nadapter_id: \"plain\" -> {quoted}\n")],
        ),
    ] {
        let shown = shown(&fixture, command, args);
        for row in rows {
            assert!(shown.contains(&row), "{command} {args:?}: {row}\n{shown}");
        }
    }

    // Another program gets the request as Verona sent it.
    let piped = fixture.output(&["invocation", &second]);
    let request = json!({"model": NAME});
    assert!(piped.contains(&format!("\n{request}\n")), "{piped}");
}

#[test]
fn json_from_each_view_is_safe_to_print_and_keeps_every_value() {
    let fixture = Fixture::new();
    let Recorded {
        session,
        first,
        second,
    } = recorded(&fixture);
    let json = |command: &str, args: &[&str]| -> Value {
        let shown = shown(&fixture, command, &[args, &["--json"]].concat());
        serde_json::from_str(&shown).expect("one JSON result")
    };
    assert_eq!(json("sessions", &["list"])[0]["title"], NAME);
    let summary = json("sessions", &["show", &session]);
    assert_eq!(summary["title"], NAME);
    assert_eq!(summary["project"]["working_directory"], NAME);
    let usage = json("usage", &[]);
    assert_eq!(usage["roles"][NAME]["invocations"], 1);
    assert_eq!(usage["models"][NAME][NAME]["input_tokens"], 8);

    let context = json("inspect", &["context"]);
    let entries = context["entries"].as_array().unwrap();
    let message = &entries[0]["content"]["content"][0]["text"];
    assert_eq!(message, NAME);
    let result = stored_result();
    assert!(entries.iter().any(|entry| entry["content"] == result));
    let error = context["preparation_error"].as_str().unwrap();
    assert!(error.contains(NAME), "{error}");
    let scope = &json("inspect", &["scopes"])["attempts"][0];
    assert_eq!(scope["goal"], NAME);
    assert_eq!(scope["narrative"], NAME);
    assert_eq!(scope["outcome"]["projections"][0]["rung"], NAME);
    let settings = json("inspect", &["settings"]);
    assert_eq!(settings["role"], NAME);
    assert_eq!(settings["model_overrides"][NAME]["model"], NAME);
    let transitions = json("inspect", &["transitions"]);
    let mut transitions = transitions["transitions"].as_array().unwrap().iter();
    assert!(transitions.any(|row| row["trigger"]["kind"] == NAME));
    let invocation = json("inspect", &["invocation", &second]);
    let request = json!({"model": NAME}).to_string();
    assert_eq!(invocation["request"]["body"], request);
    assert_eq!(invocation["source_map"], json!({NAME: [NAME]}));
    let diff = json("inspect", &["diff", "invocations", &first, &second]);
    let mut fields = diff["fields"].as_array().unwrap().iter();
    assert!(fields.any(|field| field["after"] == NAME));
}

#[test]
fn a_branch_name_cannot_control_the_terminal() {
    let fixture = Fixture::new();
    let git = fixture.root.join(verona_types::layout::GIT_MARKER);
    for dir in ["objects", "refs"] {
        fs::create_dir_all(git.join(dir)).unwrap();
    }
    fs::write(
        git.join("config"),
        "[core]\n\trepositoryformatversion = 0\n",
    )
    .unwrap();
    // Git refuses ESC and a line break in a branch name, but not these.
    let branch = "é\u{9b}2J\u{202e}é";
    fs::write(git.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
    let shown = printed(fixture.run(&["git"]).stdout);
    assert!(shown.starts_with("Branch  é\\u009B2J\\u202Eé\n"), "{shown}");
    let json: Value =
        serde_json::from_str(&printed(fixture.run(&["git", "--json"]).stdout)).unwrap();
    assert_eq!(json["branch"], branch);
}
