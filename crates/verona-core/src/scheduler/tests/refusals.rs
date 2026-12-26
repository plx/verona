//! A refused call reads by its cause, and `call_tool`'s own arguments are
//! repaired before dispatch (#912).

use verona_hooks::{Handler, HandlerError, Outcome, Point, Registry, Request};

use super::*;

/// An agent whose probes are deferred behind `tool_search` and `call_tool`.
fn deferred(script: Script, trace: &Arc<Timeline>) -> AgentLoop {
    agent_with_preamble(script, probes(trace), None, |prompt, tools| {
        RequestPreamble::assemble_with_deferred(prompt, tools, |_| true)
    })
}

fn request(agent: &AgentLoop, id: OperationId) -> Value {
    let op = agent.session().state().operations.get(id).unwrap();
    crate::controls::read_object(agent.session(), op.request_ref).unwrap()
}

/// The model reads `text` as the result of call `id`, and never as a
/// permission denial when `text` is not one.
fn reads(id: &str, text: &str) -> Turn {
    let neutral = !text.starts_with("Permission denied");
    Turn::new()
        .expect(RequestMatcher::tool_result(id))
        .expect(RequestMatcher::contains_text(text))
        .expect(RequestMatcher::new(
            "no permission denial when none was decided",
            move |request| {
                !neutral || !RequestMatcher::contains_text("Permission denied").matches(request)
            },
        ))
        .text("done")
}

/// Asserts that operation `id` was refused before it started: the model read
/// `text`, and the authorization and the result record `reason`.
pub(super) fn assert_refused(agent: &AgentLoop, id: OperationId, text: &str, reason: &str) {
    let result = recorded(agent, id);
    assert_eq!(result["is_error"], true, "{result}");
    assert_eq!(result["content"], json!([{"type": "text", "text": text}]));
    assert_eq!(result["denial"], reason);
    assert_eq!(request(agent, id)["authorization"]["denial"], reason);
    let op = agent.session().state().operations.get(id).unwrap();
    assert_eq!(op.state, OperationState::Failed);
}

#[tokio::test]
async fn an_unknown_tool_was_not_run_rather_than_denied() {
    let trace = Arc::new(Timeline::default());
    let text = "frobnicate was not run: unknown tool frobnicate";
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "frobnicate", json!({})))
        .turn(reads("a", text));
    let mut agent = agent(script, probes(&trace), None);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_refused(
        &agent,
        outcome.operations[0],
        text,
        "unknown tool frobnicate",
    );
}

#[tokio::test]
async fn a_deferred_tool_that_was_not_loaded_was_not_run() {
    let trace = Arc::new(Timeline::default());
    let reason = "the tool is deferred and has not been loaded";
    let text = format!("probe was not run: {reason}");
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "probe", json!({})))
        .turn(reads("a", &text));
    let mut agent = deferred(script, &trace);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_refused(&agent, outcome.operations[0], &text, reason);
    assert!(trace.seen.lock().unwrap().is_empty());
}

/// Refuses every call it sees.
struct Veto;

#[async_trait]
impl Handler for Veto {
    async fn run(&self, _: &Request) -> Result<Outcome, HandlerError> {
        Ok(Outcome::Block {
            reason: "Ask the reviewer before probing.".into(),
        })
    }
}

#[tokio::test]
async fn a_hook_refusal_was_not_run_rather_than_denied() {
    let trace = Arc::new(Timeline::default());
    let reason = "Ask the reviewer before probing.";
    let text = format!("probe was not run: {reason}");
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "probe", json!({"label": "hooked"})))
        .turn(reads("a", &text));
    let mut agent = agent(script, probes(&trace), None);
    let mut hooks = Registry::default();
    hooks
        .register(Point::BeforeTool, "veto", Arc::new(Veto))
        .unwrap();
    agent.install_hooks(hooks).await.unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_refused(&agent, outcome.operations[0], &text, reason);
    assert!(trace.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_permission_rule_still_denies_permission() {
    let trace = Arc::new(Timeline::default());
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "change", json!({})))
        .turn(reads("a", "Permission denied for change: deny: matches"));
    let mut agent = agent(script, probes(&trace), None);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::deny(ToolSelector::name("change")));
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let id = outcome.operations[0];
    let reason = recorded(&agent, id)["denial"].as_str().unwrap().to_owned();
    assert!(reason.starts_with("deny: matches"), "{reason}");
    assert_eq!(recorded(&agent, id)["decision"]["effect"], "deny");
    assert_refused(
        &agent,
        id,
        &format!("Permission denied for change: {reason}"),
        &reason,
    );
    assert!(trace.seen.lock().unwrap().is_empty());
}

/// The CLI checks its configured rules before a session starts (#1353). The
/// scheduler still compiles them for each turn's calls, along with rules that
/// came later, such as a remembered approval.
#[tokio::test]
async fn a_rule_that_cannot_be_used_ends_the_run_before_any_call_starts() {
    let trace = Arc::new(Timeline::default());
    let script = Script::new().turn(Turn::new().tool_call("a", "probe", json!({})).tool_call(
        "b",
        "change",
        json!({}),
    ));
    let mut agent = agent(script, probes(&trace), None);
    agent
        .scheduler
        .rules
        .push(Layer::User, Rule::deny(ToolSelector::glob("{a")));
    let error = agent.run().await.unwrap_err();
    assert!(
        matches!(
            &error,
            LoopError::Schedule(ScheduleError::Rules(MatcherError::InvalidGlob { .. }))
        ),
        "{error:?}"
    );
    assert!(trace.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn call_tool_arguments_sent_as_a_string_run_the_target_with_the_object() {
    let trace = Arc::new(Timeline::default());
    let note = "Verona repaired the tool arguments before running the tool:\n\
                - arguments.arguments: parsed the string as JSON";
    let script = Script::new()
        .turn(Turn::new().tool_call("find", "tool_search", json!({"query": "probe"})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("find"))
                .tool_call(
                    "manual",
                    "call_tool",
                    json!({"name": "probe", "arguments": "{\"label\": \"manual\"}"}),
                ),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("manual"))
                .expect(RequestMatcher::contains_text(note))
                .expect(RequestMatcher::contains_text("manual"))
                .text("done"),
        );
    let mut agent = deferred(script, &trace);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(*trace.seen.lock().unwrap(), ["start manual", "end manual"]);

    // The request records the target with the parsed arguments, and the
    // repair to the envelope that named it.
    let request = request(&agent, outcome.operations[1]);
    assert_eq!(request["name"], "probe");
    assert_eq!(request["id"], "manual");
    assert_eq!(request["arguments"], json!({"label": "manual"}));
    let authorization = &request["authorization"];
    assert_eq!(
        authorization["argument_repairs"],
        json!([{"envelope": "call_tool", "pointer": "/arguments", "kind": "parsed_json_string"}])
    );
    assert!(authorization.get("denial").is_none());
    assert!(!authorization.to_string().contains("manual"));
    // The receipt keeps the tool's own result.
    assert_eq!(
        recorded(&agent, outcome.operations[1])["content"],
        json!([{"type": "text", "text": "manual"}])
    );
}

#[tokio::test]
async fn call_tool_arguments_that_still_fail_are_refused_with_the_errors() {
    let trace = Arc::new(Timeline::default());
    let errors = "The tool arguments do not match the tool's input schema:\n\
                  - arguments: missing required property \"arguments\"";
    let text = format!("call_tool was not run: {errors}");
    let script = Script::new()
        .turn(Turn::new().tool_call("find", "tool_search", json!({"query": "probe"})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("find"))
                .tool_call("manual", "call_tool", json!({"name": "probe"})),
        )
        .turn(reads("manual", &text));
    let mut agent = deferred(script, &trace);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_refused(&agent, outcome.operations[1], &text, errors);
    assert_eq!(request(&agent, outcome.operations[1])["name"], "call_tool");
    assert!(trace.seen.lock().unwrap().is_empty());
}

/// A link inside the root that leads out of every root is the path policy's
/// permission decision. Each call is refused before its tool runs, whether
/// the link names a file or a directory on the way (#991).
#[cfg(unix)]
#[tokio::test]
async fn a_link_out_of_every_root_is_denied_permission_before_the_tool_runs() {
    use std::os::unix::fs::symlink;

    use verona_exec::{process::Shell, shell_tool::ShellTool};
    use verona_tools_fs::{
        grep::GrepTool, read::ReadTool, state::FileStateTracker, write::WriteTool,
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "marker").unwrap();
    symlink(outside.join("secret.txt"), root.join("link.txt")).unwrap();
    symlink(&outside, root.join("linkdir")).unwrap();
    // The record names the canonical target, which on macOS is under
    // /private/var rather than the /var the temporary directory names.
    let outside = outside.canonicalize().unwrap();
    let calls = [
        (
            "read",
            json!({"path": "link.txt"}),
            "link.txt",
            outside.join("secret.txt"),
        ),
        (
            "grep",
            json!({"pattern": "marker", "path": "linkdir"}),
            "linkdir",
            outside.clone(),
        ),
        (
            "write",
            json!({"path": "linkdir/new.txt", "content": "leaked"}),
            "linkdir/new.txt",
            outside.join("new.txt"),
        ),
        (
            "shell",
            json!({"command": "touch made", "cwd": "linkdir"}),
            "linkdir",
            outside.clone(),
        ),
    ]
    .map(|(tool, arguments, shown, target)| {
        let reason = format!("{} is outside the workspace", target.display());
        let text = format!(
            "Permission denied for {tool}: {shown} follows a symbolic link that leads outside \
             the workspace"
        );
        (tool, arguments, reason, text)
    });
    let mut first = Turn::new();
    let mut last = Turn::new();
    for (tool, arguments, _, text) in &calls {
        first = first.tool_call(*tool, *tool, arguments.clone());
        last = last
            .expect(RequestMatcher::tool_result(*tool))
            .expect(RequestMatcher::contains_text(text.as_str()));
    }
    let environment: SharedEnvironment = Arc::new(
        LocalEnvironment::new(&root)
            .unwrap()
            .with_shell(Shell::system()),
    );
    let files = Arc::new(FileStateTracker::new());
    let mut agent = agent(
        Script::new().turn(first).turn(last.text("done")),
        vec![
            Arc::new(ReadTool::new(Arc::clone(&files))),
            Arc::new(GrepTool::new()),
            Arc::new(WriteTool::new(files)),
            Arc::new(ShellTool::new()),
        ],
        Some(EnvironmentHandle::new(environment)),
    );
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.operations.len(), calls.len());
    for (id, (_, _, reason, text)) in outcome.operations.iter().zip(&calls) {
        assert_refused(&agent, *id, text, reason);
    }
    // Neither the write nor the shell created anything outside the root.
    let names: Vec<_> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["secret.txt"]);
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "marker"
    );
    tmp.close().unwrap();
}
