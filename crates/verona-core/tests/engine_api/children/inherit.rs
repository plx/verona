//! An agent with `model: inherit` runs on the model that asked for it (#1371).
use super::preamble::builder;
use super::*;
use std::{path::Path, sync::Mutex};
use verona_commands::{
    agent::Agent,
    claude::{self, Sources},
};

/// A Claude agent that inherits, and a Verona agent on the other provider.
fn agents() -> [Agent; 2] {
    let helper = "---\nname: helper\ndescription: Help.\nmodel: inherit\n---\nHelp.";
    let helper = claude::agent(Path::new("helper.md"), helper, &Sources::default());
    let pinned =
        "---\ndescription: Lead.\nmodel: {provider: other, model: pinned-model}\n---\nLead.";
    let pinned = Agent::parse(Path::new("lead.md"), pinned);
    [
        helper.expect("a Claude agent").value,
        pinned.expect("a Verona agent"),
    ]
}

fn spawn(agent: &str) -> Turn {
    Turn::new().tool_call(agent, "child_spawn", json!({"task":"Work.","agent":agent}))
}

/// Ends a turn. A session and its child on one provider can take these in any
/// order.
fn done() -> Turn {
    Turn::new().text("Done.")
}

/// Waits for the one child that `handle` started after `earlier`.
async fn child(engine: &Engine, handle: &SessionHandle, earlier: &[SessionId]) -> SessionHandle {
    handle.wait_idle().await.expect("finish the turn");
    let children = replayed(handle).await.session.children;
    let mut new = children.keys().filter(|id| !earlier.contains(id));
    let session = *new.next().expect("a child session");
    assert_eq!(new.next(), None);
    // A child that has finished its task is no longer active.
    let child = if let Some(child) = engine.active(session) {
        child
    } else {
        let command = Command::ResumeSession { session };
        let command = ClientCommand::new(format!("resume/{session}"), command);
        engine.open(command).await.expect("open the child")
    };
    child.wait_idle().await.expect("finish the task");
    child
}

fn models(provider: &ScriptedProvider) -> Vec<String> {
    let requests = provider.canonical_requests().into_iter();
    let mut models: Vec<_> = requests.map(|request| request.model.to_string()).collect();
    models.sort();
    models
}

#[tokio::test(start_paused = true)]
async fn an_inheriting_agent_runs_on_the_model_that_asked_for_it_at_any_depth() {
    let f = Fixture::new();
    let (tx, asked) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    let signal = Matcher::new("the first request", move |_| {
        let tx = tx.lock().expect("test sender lock").take();
        tx.is_some_and(|tx| tx.send(()).is_ok())
    });
    let first = spawn("helper").expect(signal).delay(Duration::from_secs(1));
    let main = ScriptedProvider::new(Script::new().turns([first, done(), done()]));
    let other = ScriptedProvider::new(Script::new().turns([spawn("helper"), done(), done()]));
    let engine = builder(&f, &main, &other)
        .with_child_tools(agents())
        .build();
    let parent = engine.open(start()).await.unwrap();

    // The user picks another model while the first one still answers.
    parent.submit(message(&parent)).await.unwrap();
    asked.await.expect("the first request");
    pin_child_model(&parent, "main", "later-model").await;
    let helper = child(&engine, &parent, &[]).await;
    let on = |model: &str| [("child".to_owned(), model.to_owned())];
    assert_eq!(child_resolutions(&helper).await, on("main-model"));
    assert_eq!(models(&main), ["later-model", "main-model", "main-model"]);

    // The parent of the next helper is itself a child, on another provider.
    main.push(spawn("lead"));
    main.push(done());
    let content = vec![InputPart::text("Continue.")];
    let session = parent.id();
    let command = Command::SendMessage { session, content };
    let command = ClientCommand::new("msg/2", command);
    parent.submit(command).await.unwrap();
    let lead = child(&engine, &parent, &[helper.id()]).await;
    let helper = child(&engine, &lead, &[]).await;
    assert_eq!(child_resolutions(&helper).await, on("pinned-model"));
    assert_eq!(models(&other), ["pinned-model"; 3]);
    main.assert_finished();
    other.assert_finished();
}
