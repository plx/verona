//! Replay follows the wire dialect each invocation recorded (#839).
//!
//! Every case uses a tool round that only Responses can lower natively: a
//! user message sits between the call and its result. Messages needs the
//! result in the user turn right after the call, so its rules judge the round
//! incomplete and a trace of it falls back to the cached rendering.

use super::*;
use crate::r#loop::AgentLoop;
use verona_model::invocation::{InvocationProgress, InvocationProgressed};
use verona_provider::adapter::{AdapterInfo, ProviderAdapter};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};

fn adapter(id: &str, dialect: WireDialect) -> ScriptedProvider {
    ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new(id, "test"))
            .dialect(dialect),
    )
}

/// The round, appended after `after`, and the ids of its entries.
pub(super) fn split_round(s: &mut Session) -> (ProtocolGroupId, EntryId, Vec<EntryId>) {
    let after = s.state().context.head().unwrap().head_id().unwrap();
    let group = s.next_id();
    let call = Item::assistant(vec![ToolCallBlock::new("a", "read", json!({})).into()]);
    let batch = vec![
        content(s, &call, Some(group)),
        content(
            s,
            &Item::text(Role::User, "Message before the completed result"),
            None,
        ),
        content(s, &answer("a", "finished"), Some(group)),
    ];
    let selected = batch.iter().map(|entry| entry.id).collect();
    append_items(s, batch);
    (group, after, selected)
}

/// A reopened session whose last invocation was prepared over the round
/// and acknowledged.
struct Recorded {
    s: Session,
    group: ProtocolGroupId,
    after: EntryId,
    selected: Vec<EntryId>,
    invocation: InvocationId,
}

impl Recorded {
    fn input(&self) -> &InvocationInput {
        &self
            .s
            .state()
            .invocations
            .get(self.invocation)
            .unwrap()
            .input
    }
}

/// Records an invocation `adapter` prepares over the round. Without `keep`,
/// the input is stored as the harness wrote it before inputs recorded their
/// dialect.
fn recorded(adapter: &ScriptedProvider, keep: bool) -> Recorded {
    let mut s = session();
    let (group, after, selected) = split_round(&mut s);
    let mut prepared = with_input(&s, |input, materializer| {
        let materializer = materializer.with_dialect(adapter.dialect(&input.config.model));
        prepare(input, &materializer, &NoHooks, adapter, s.store()).unwrap()
    });
    if !keep {
        prepared.input.wire_dialect = None;
    }
    let invocation_id = prepared.input.invocation_id;
    let acknowledged = Payload::InvocationDispatched(InvocationProgressed {
        invocation_id,
        progress: InvocationProgress::Acknowledged,
    });
    s.commit(vec![
        EventDraft::new(s.next_id(), ActorRef::Harness, prepared.payload()),
        EventDraft::new(s.next_id(), ActorRef::Harness, acknowledged),
    ])
    .unwrap();
    let row = s
        .env()
        .journal
        .read_events(&s.id(), verona_model::id::Seq::ZERO)
        .unwrap()
        .into_iter()
        .find(|event| event.kind.as_str() == "invocation.prepared")
        .unwrap();
    assert_eq!(row.data.get("wire_dialect").is_some(), keep);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(reopened.state(), s.state());
    Recorded {
        s: reopened,
        group,
        after,
        selected,
        invocation: invocation_id,
    }
}

/// The cost a fold of the round into a trace records. The trace caches a
/// rendering, so the fold is legal under either dialect's rules.
fn fold_cost(s: &Session, after: EntryId, selected: &[EntryId]) -> u64 {
    let event = s.next_id();
    let projection = trace(s, event, selected, 0, true);
    let mut transition = fold_transition(s, after, None, event, projection).unwrap();
    crate::scope_tools::cost::record(s, s.state(), &mut transition).unwrap();
    transition.cost.unwrap().tokens_billed_again
}

#[test]
fn replay_takes_the_recorded_dialect_and_the_adapter_id_only_without_one() {
    // Azure and Open Responses adapters are named after their deployment.
    for (id, dialect, keep, responses) in [
        ("azure.r.d", WireDialect::Responses, true, true),
        ("lab-responses", WireDialect::Responses, true, true),
        ("bedrock", WireDialect::Messages, true, false),
        // Rows written before inputs recorded their dialect.
        ("azure.r.d", WireDialect::Responses, false, false),
        ("openai", WireDialect::Responses, false, true),
        ("anthropic", WireDialect::Messages, false, false),
    ] {
        let case = format!("{id} recorded={keep}");
        let r = recorded(&adapter(id, dialect), keep);
        let expected = if responses {
            WireDialect::Responses
        } else {
            WireDialect::Messages
        };
        assert_eq!(recorded_dialect(r.input()), expected, "{case}");

        let state = r.s.state();
        let entries = state.context.head().unwrap().entries();
        let rules =
            StoreMaterializer::for_invocation(r.s.store(), state, Some(r.invocation)).cut_rules();
        assert_eq!(rules.group_complete(r.group, &entries), responses, "{case}");

        // Responses replays the archived round as native copies, which the
        // cut bills again. Messages shows the cached rendering instead.
        let billed = fold_cost(&r.s, r.after, &r.selected);
        assert_eq!(billed > 0, responses, "{case}: billed {billed}");
    }
}

#[test]
fn every_dialect_survives_the_journal() {
    for dialect in [
        WireDialect::Messages,
        WireDialect::Responses,
        WireDialect::ChatCompletions,
        WireDialect::Gemini,
    ] {
        let r = recorded(&adapter("lab", dialect), true);
        assert_eq!(r.input().wire_dialect, Some(to_recorded(dialect)));
        assert_eq!(recorded_dialect(r.input()), dialect);
    }
}

/// An agent that hands off on its first request: the main model accepts far
/// less input than the context holds, and a compaction model summarizes it.
pub(super) fn compacting(s: Session, adapter: Arc<ScriptedProvider>) -> AgentLoop {
    use crate::r#loop::{LoopConfig, LoopSetup};
    use crate::roles::RoleProviders;
    use verona_config::layer::{Layer, LayerData};
    use verona_config::load::Config;
    use verona_config::schema::Schema;
    use verona_provider::adapter::Credentials;

    let limits =
        |input| json!({"tool_call":true,"limit":{"context":240_000,"input":input,"output":4096}});
    let catalog = verona_catalog::snapshot::from_models_dev_value(
        json!({"local":{"models":{"main":limits(4096),"compact":limits(200_000)}}}),
        None,
    )
    .unwrap();
    let settings = r#"
[roles.main]
[roles.compaction]
[providers.priority]
global = ["local"]
[providers.local.roles.main]
model = "main"
[providers.local.roles.compaction]
model = "compact"
"#;
    let config = Config::from_layers(
        Schema::builtin(),
        vec![LayerData::from_toml(Layer::User, "user.toml", settings).unwrap()],
    )
    .unwrap();
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&adapter),
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(verona_tools::registry::ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("main")),
    };
    let mut providers = RoleProviders::new(catalog);
    providers.register("local", adapter, Credentials::None);
    AgentLoop::start_with_providers(s, setup, Some(&config), providers).unwrap()
}

#[tokio::test]
async fn compaction_summarizes_and_hands_off_under_the_invocation_dialect() {
    use crate::r#loop::LoopStop;

    for (id, dialect) in [
        ("azure.r.d", WireDialect::Responses),
        ("bedrock", WireDialect::Messages),
    ] {
        let mut s = session();
        let (_, after, selected) = split_round(&mut s);
        let event = s.next_id();
        let projection = trace(&s, event, &selected, 0, true);
        fold_trace(&mut s, after, event, projection).unwrap();
        let filler = content(
            &s,
            &Item::text(Role::User, "test results ".repeat(12_000)),
            None,
        );
        append_items(&mut s, vec![filler]);
        let reopened = Session::open(s.env().clone(), s.id()).unwrap();

        let provider = Arc::new(ScriptedProvider::new(
            Script::new()
                .adapter_info(AdapterInfo::new(id, "test"))
                .dialect(dialect)
                .turn(Turn::new().text("Historical checks complete."))
                .turn(Turn::new().text("Done.")),
        ));
        let mut agent = compacting(reopened, Arc::clone(&provider));
        let run = Box::pin(agent.run()).await.unwrap();
        assert_eq!(run.stop, LoopStop::EndTurn, "{id}");
        let [summary, _resumed] = run.invocations.as_slice() else {
            panic!("{id}: expected compaction then continuation")
        };
        provider.assert_finished();
        let state = agent.session().state();
        let input = &state.invocations.get(*summary).unwrap().input;
        assert_eq!(input.wire_dialect, Some(to_recorded(dialect)), "{id}");

        // The summary input shows the archived round natively under
        // Responses, and as its cached rendering under Messages.
        let compact = serde_json::to_string(&provider.canonical_requests()[0]).unwrap();
        let responses = dialect == WireDialect::Responses;
        assert_eq!(compact.contains("Called read"), responses, "{id}");
        assert_eq!(compact.contains("cached account"), !responses, "{id}");
    }
}
