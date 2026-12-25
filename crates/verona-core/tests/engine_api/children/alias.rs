//! A client can choose a model by an alias of the catalog. A child runs on the
//! model that its parent runs on, also when the alias has moved to another
//! model since (#1490).
use super::preamble::{ask, resume, start_with};
use super::*;
use verona_catalog::model::Catalog;
use verona_core::{
    roles::RoleProviders,
    session::{Session, SessionEnv},
};

/// The models that `mine` names before and after the catalog changes. The
/// provider keeps data to serve the first one.
const FIRST: &str = "claude-opus-5-6";
const SECOND: &str = "claude-sonnet-5-6";
const PROVIDER: &str = "anthropic";

/// The bundled models, with the alias `mine` for `model`.
fn catalog(model: &str) -> Catalog {
    let bundled = verona_catalog::snapshot::bundled().expect("the bundled catalog");
    let models = bundled.models().cloned().map(|mut entry| {
        if entry.provider.as_str() == PROVIDER && entry.id.as_str() == model {
            entry.aliases = vec!["mine".into()];
        }
        entry
    });
    Catalog::new(None, models.collect::<Vec<_>>()).expect("a catalog")
}

/// An engine whose `main` role is on a third model, with `policy` for the
/// provider's data.
fn engine(f: &Fixture, p: &ScriptedProvider, catalog: Catalog, policy: toml::Table) -> Engine {
    let mut roles = RoleProviders::new(catalog);
    roles.register(PROVIDER, Arc::new(p.clone()), Credentials::None);
    let mut config = toml::toml! {
        [roles.main]
        [providers.priority]
        global = ["anthropic"]
        [providers.anthropic.roles.main]
        model = "claude-haiku-4-5"
    };
    let provider = config["providers"]["anthropic"].as_table_mut();
    provider
        .expect("a table")
        .insert("data_policy".into(), policy.into());
    let config = verona_config::load::Loader::new().defaults(config);
    f.builder_with_provider(p.clone())
        .roles(roles)
        .config(config.load().expect("a configuration"))
        .interactive_approvals()
        .build()
}

fn answers(count: usize) -> ScriptedProvider {
    let turns = std::iter::repeat_with(|| Turn::new().text("Done.")).take(count);
    ScriptedProvider::new(turns.fold(Script::new(), Script::turn))
}

/// The choice of `model` for `main`.
fn choice(model: &str) -> Control {
    Control::ModelOverride {
        role: "main".into(),
        provider: PROVIDER.into(),
        model: model.into(),
        effort: None,
    }
}

async fn choose(session: &SessionHandle, model: &str) {
    let command = Command::SetControl {
        session: session.id(),
        control: choice(model),
    };
    let command = ClientCommand::new(format!("choose/{model}"), command);
    session.submit(command).await.expect("choose the model");
}

/// Starts a child in the `main` role, for which its parent has a choice.
async fn spawn(engine: &Engine, parent: &SessionHandle) -> ChildSession {
    let role = verona_core::api::ChildRole {
        role: "main".into(),
        ..Default::default()
    };
    engine
        .spawn_child_with_role(parent, SystemIdGen.next_id(), "task", role)
        .await
        .expect("start a child")
}

fn sent(provider: &ScriptedProvider) -> Vec<String> {
    let requests = provider.canonical_requests().into_iter();
    requests.map(|request| request.model.to_string()).collect()
}

/// The model of each choice, as the events tell a client. The stream ends
/// because the session has no writer.
async fn shown(closed: SessionReader) -> Vec<String> {
    let events = closed.subscribe(Seq::ZERO).await.expect("subscribe");
    let events: Vec<_> = events.try_collect().await.expect("read the events");
    let choices = events.into_iter().filter_map(|event| match event {
        ClientEvent::Durable(row) => match row.event {
            Durable::ControlChanged {
                control: Control::ModelOverride { model, .. },
            } => Some(model.to_string()),
            _ => None,
        },
        _ => None,
    });
    choices.collect()
}

/// Appends the choice of `model` to a session without a writer, exactly as it
/// is, like an engine from before #1490.
fn record_as_named(f: &Fixture, session: SessionId, model: &str) {
    let store = ProjectStore::open(f.root.join("data"), Arc::new(ModelIndexer));
    let env = SessionEnv::for_project(&Arc::new(store.expect("open the project")));
    let mut session = Session::open(env, session).expect("open the session");
    session.set_control(choice(model)).expect("record a choice");
}

#[tokio::test]
async fn a_choice_by_alias_is_recorded_by_the_models_id() {
    let f = Fixture::new();
    let turns = [
        Turn::new().tool_call("change", "change", json!({})),
        Turn::new().text("Done."),
        Turn::new().text("Done."),
    ];
    let p = ScriptedProvider::new(Script::new().turns(turns));
    let engine = engine(&f, &p, catalog(FIRST), toml::Table::new());
    // At the start, then while no turn runs and then during a turn.
    let controls = vec![choice("mine")];
    let session = engine.open(start_with(controls)).await.expect("start");
    choose(&session, SECOND).await;
    choose(&session, "nobody").await;
    let mut approvals = session.approvals();
    session.submit(message(&session)).await.expect("ask");
    let asked = approvals.wait_for(|asked| !asked.is_empty()).await;
    let approval = asked.expect("a question")[0].id.clone();
    choose(&session, "mine").await;
    let answer = Command::AnswerApproval {
        session: session.id(),
        approval,
        answer: ApprovalAnswer::AllowOnce,
    };
    let answer = ClientCommand::new("answer", answer);
    session.submit(answer).await.expect("answer");
    session.wait_idle().await.expect("finish the turn");

    // The provider gets a name that no catalog knows as it is.
    assert_eq!(sent(&p), ["nobody", FIRST]);
    let closed = session.reader();
    drop((session, engine));
    assert_eq!(shown(closed).await, [FIRST, SECOND, "nobody", FIRST]);
}

#[tokio::test]
async fn a_child_of_a_resumed_session_runs_on_the_model_that_its_parent_chose_by_alias() {
    for recorded_before in [false, true] {
        let f = Fixture::new();
        let p = answers(1);
        let before = engine(&f, &p, catalog(FIRST), toml::Table::new());
        let parent = before.open(start()).await.expect("start");
        let id = parent.id();
        if recorded_before {
            drop((parent, before));
            record_as_named(&f, id, "mine");
        } else {
            choose(&parent, "mine").await;
            ask(&parent, 1).await;
            assert_eq!(sent(&p), [FIRST]);
            drop((parent, before));
        }

        let p = answers(4);
        let now = engine(&f, &p, catalog(SECOND), toml::Table::new());
        let parent = resume(&now, id).await;
        ask(&parent, 2).await;
        let child = spawn(&now, &parent).await;
        child.join().await.expect("finish the task");
        // The child has the id too, for its own children.
        let grandchild = spawn(&now, child.handle()).await;
        grandchild.join().await.expect("finish the task");
        assert_eq!(sent(&p), [FIRST; 3], "before #1490: {recorded_before}");
        // The alias means the other model to a new session.
        let new = start_with(vec![choice("mine")]);
        let new = now.open(new).await.expect("start");
        ask(&new, 1).await;
        assert_eq!(sent(&p)[3], SECOND);
    }
}

#[tokio::test]
async fn a_child_looks_up_a_name_that_only_the_current_catalog_knows() {
    let f = Fixture::new();
    let before = engine(&f, &answers(0), Catalog::default(), toml::Table::new());
    let parent = before.open(start()).await.expect("start");
    choose(&parent, "mine").await;
    let id = parent.id();
    drop((parent, before));

    let p = answers(2);
    let now = engine(&f, &p, catalog(SECOND), toml::Table::new());
    let parent = resume(&now, id).await;
    ask(&parent, 1).await;
    let child = spawn(&now, &parent).await;
    child.join().await.expect("finish the task");
    assert_eq!(sent(&p), ["mine", SECOND]);
}

/// Neither the model that has the alias now nor an approval of the alias gets
/// the parent's model past the policy that the child starts with.
#[tokio::test]
async fn a_data_policy_judges_the_model_that_a_child_inherits_by_its_id() {
    for recorded_before in [false, true] {
        for current in [Catalog::default(), catalog(SECOND)] {
            let f = Fixture::new();
            let before = engine(&f, &answers(0), catalog(FIRST), toml::Table::new());
            let parent = before.open(start()).await.expect("start");
            let id = parent.id();
            if !recorded_before {
                choose(&parent, "mine").await;
            }
            drop((parent, before));
            if recorded_before {
                record_as_named(&f, id, "mine");
            }

            let p = answers(0);
            let policy = toml::toml! {
                retention = "zero"
                zero_retention_models = ["mine"]
            };
            let now = engine(&f, &p, current, policy);
            let parent = resume(&now, id).await;
            let child = spawn(&now, &parent).await;
            let result = child.join().await.expect("the child's result");
            assert_eq!(result.status, verona_core::api::ChildStatus::Failed);
            let reason = format!("{FIRST} needs 30-day data retention");
            let failed = result.reason.as_deref().unwrap_or_default();
            assert!(failed.contains(&reason), "{result:?}");
            assert_eq!(sent(&p), [""; 0]);
        }
    }
}

#[tokio::test]
async fn the_debug_output_of_a_session_does_not_list_its_catalog() {
    let f = Fixture::new();
    let engine = engine(&f, &answers(0), catalog(FIRST), toml::Table::new());
    let session = engine.open(start()).await.expect("start");
    let debug = format!("{session:?}");
    // The session's configuration names no model of this provider.
    let google: Vec<_> = catalog(FIRST)
        .models()
        .filter(|model| model.provider.as_str() == "google")
        .map(|model| model.id.to_string())
        .collect();
    assert_ne!(google, [""; 0]);
    for model in google {
        assert!(!debug.contains(&model), "{model} in {debug}");
    }
}
