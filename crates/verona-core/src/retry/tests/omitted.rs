//! A block that the adapter leaves out costs nothing, also when a session
//! changes its provider and comes back (#1263).

use async_trait::async_trait;
use serde_json::{Value, json};
use verona_catalog::snapshot::from_models_dev_value;
use verona_content::block::{
    ContentBlock, ProviderBinding, ReasoningBlock, ServerToolCallBlock, ServerToolResultBlock,
};
use verona_model::control::{ControlChange, DecisionKind};
use verona_model::proposal::ApprovalMode;
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_prompt::system::SystemPrompt;
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_openai::client::OpenAiClient;
use verona_tokens::estimator::TokenEstimator;
use verona_tokens::heuristic::{HeuristicEstimator, REQUEST_OVERHEAD_TOKENS};
use verona_tools::context::ToolContext;
use verona_tools::meta::ToolMeta;
use verona_tools::registry::ToolOrigin;
use verona_tools::result::{ToolContent, ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_tools_web::search::{Settings, WebSearch};
use verona_types::{BaselineTokens, MediaType};

use super::*;
use crate::api::entry_costs;

const CLAUDE: &str = "claude-opus-4-8";
/// The built-in catalog says that this model reads images but no PDFs.
const GPT: &str = "gpt-5.4-mini";

/// The input limit of [`GPT`]. The results of a [`search`] do not fit in it.
const GPT_LIMIT: u64 = 8_000;

const ANSWER: &str = "It is sunny, so you do not need an umbrella today.";

/// Lowers with a real adapter and answers from a script.
#[derive(Debug)]
struct Native {
    wire: Box<dyn ProviderAdapter>,
    script: ScriptedProvider,
    breakpoints: Option<u32>,
}

impl ProviderAdapter for Native {
    fn info(&self) -> AdapterInfo {
        self.wire.info()
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        Capabilities {
            max_cache_breakpoints: self.breakpoints,
            ..self.wire.capabilities(model)
        }
    }

    fn dialect(&self, model: &ModelId) -> WireDialect {
        self.wire.dialect(model)
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        self.wire.lower(request)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        self.script.stream(request, credentials, cancel)
    }
}

/// A session that starts on Claude and can change to GPT. `tools` adds the
/// tools that it has.
fn session(
    claude: Vec<Turn>,
    gpt: Vec<Turn>,
    tools: impl FnOnce(LoopSetup) -> LoopSetup,
) -> AgentLoop {
    session_with_limit(300_000, claude, gpt, tools)
}

/// A [`session`] in which Claude accepts `limit` input tokens. Claude also
/// writes the summary of a compaction.
pub(super) fn session_with_limit(
    limit: u64,
    claude: Vec<Turn>,
    gpt: Vec<Turn>,
    tools: impl FnOnce(LoopSetup) -> LoopSetup,
) -> AgentLoop {
    let native = |wire, turns| {
        Arc::new(Native {
            wire,
            script: ScriptedProvider::new(Script::new().turns(turns)),
            breakpoints: Some(2),
        })
    };
    let claude = native(Box::new(AnthropicClient::new().unwrap()), claude);
    let gpt = native(Box::new(OpenAiClient::new().unwrap()), gpt);
    let model = |input: u64| json!({"tool_call":true,"limit":{"input":input,"context":400_000,"output":4096}});
    let catalog = json!({
        "anthropic":{"models":{CLAUDE:model(limit)}},
        "openai":{"models":{GPT:model(GPT_LIMIT)}},
    });
    let mut providers = RoleProviders::new(from_models_dev_value(catalog, None).unwrap());
    providers.register(
        "anthropic",
        Arc::<Native>::clone(&claude),
        Credentials::None,
    );
    providers.register("openai", gpt, Credentials::None);
    let config = Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [roles.compaction]
            [providers.priority]
            global = ["anthropic", "openai"]
            [providers.anthropic.roles.main]
            model = "claude-opus-4-8"
            [providers.anthropic.roles.compaction]
            model = "claude-opus-4-8"
            [providers.openai.roles.main]
            model = "gpt-5.4-mini"
        })
        .load()
        .unwrap();
    let mut session = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
    let approve = ControlChange::ApprovalMode {
        decision: DecisionKind::LifecycleProposal,
        mode: ApprovalMode::AcceptAll,
    };
    session
        .commit(vec![EventDraft::new(
            session.next_id(),
            ActorRef::User,
            Payload::ControlChanged(approve),
        )])
        .unwrap();
    let setup = tools(LoopSetup {
        adapter: claude,
        credentials: Credentials::None,
        tools: Arc::new(ToolRegistry::new()),
        preamble: RequestPreamble::default(),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("legacy")),
    });
    AgentLoop::start_with_providers(session, setup, Some(&config), providers).unwrap()
}

/// A tool that returns a PDF.
struct Scan;

#[async_trait]
impl Tool for Scan {
    fn name(&self) -> &'static str {
        "scan"
    }

    fn description(&self) -> &'static str {
        "Scan a page."
    }

    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }

    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        let page = ToolContent::Document {
            media_type: MediaType::APPLICATION_PDF,
            data: "JVBERi0=".into(),
            title: "page.pdf".into(),
        };
        Ok(ToolResult::new(vec![page]))
    }
}

/// Adds the search that a provider can run itself, and [`Scan`].
fn hosted_search(setup: LoopSetup) -> LoopSetup {
    let settings = Settings {
        hosted: true,
        searxng_url: None,
    };
    let search = WebSearch::configured(settings).unwrap().unwrap();
    let registration = search.registration();
    let mut tools = ToolRegistry::new();
    tools
        .register(ToolOrigin::Builtin, Arc::new(search))
        .unwrap();
    tools.register(ToolOrigin::Builtin, Arc::new(Scan)).unwrap();
    let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools);
    preamble.set_web_search(Some(registration));
    LoopSetup {
        tools: Arc::new(tools),
        preamble,
        ..setup
    }
}

/// A search that `provider` ran, with the long encrypted text that it returns.
fn search(provider: &str) -> [ContentBlock; 2] {
    let encrypted: String = (0..1_000_u32)
        .map(|part| ObjectRef::of(&part.to_le_bytes()).to_string())
        .collect();
    let call = ServerToolCallBlock {
        provider: provider.into(),
        id: "srvtoolu_1".into(),
        name: "web_search".into(),
        input: json!({"query":"weather"}),
        caller: None,
    };
    let result = ServerToolResultBlock {
        provider: provider.into(),
        call_id: call.id.clone(),
        result_type: "web_search_tool_result".into(),
        content: json!([{"type":"web_search_result","title":"Forecast",
            "url":"https://example.org/weather","encrypted_content":encrypted}]),
        caller: None,
    };
    [call.into(), result.into()]
}

/// An answer that `provider` searched for, or the same answer without the
/// search.
pub(super) fn answer(searched: Option<&str>) -> Turn {
    searched
        .into_iter()
        .flat_map(search)
        .fold(Turn::new(), Turn::block)
        .text(ANSWER)
}

/// Asks once more, and returns the invocation that answered.
async fn ask(agent: &mut AgentLoop) -> InvocationId {
    agent.submit(&Item::text(Role::User, "Go on.")).unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    // A compaction would add an invocation.
    let [id] = outcome.invocations[..] else {
        panic!("expected one invocation: {outcome:?}");
    };
    id
}

pub(super) fn reconciled(agent: &AgentLoop, id: InvocationId) -> Reconciliation {
    let [attempt] = &attempts(agent.session(), id)[..] else {
        panic!("expected one attempt");
    };
    attempt.input_reconciliation.clone().unwrap()
}

/// What the context inspector reports for each entry.
fn inspected(agent: &AgentLoop, latest: InvocationId) -> Vec<BaselineTokens> {
    let session = agent.session();
    let state = session.state();
    let input = &state.invocations.get(latest).unwrap().input;
    let frozen: FrozenModelConfig = read_object(session, input.model_config_ref).unwrap();
    let model = frozen.config.model.as_str();
    let costs = entry_costs(
        session.store(),
        state,
        session.epoch().unwrap(),
        Some((input, &frozen.config)),
        EstimatorRegistry::default()
            .estimator_for(&input.adapter_id, model)
            .as_ref(),
    )
    .unwrap();
    let entries = state.context.head().unwrap().entries();
    entries.iter().map(|entry| costs[&entry.id()]).collect()
}

fn use_gpt(agent: &mut AgentLoop) {
    let control = Control::ModelOverride {
        role: "main".into(),
        provider: "openai".into(),
        model: GPT.into(),
        effort: None,
    };
    agent.session_mut().set_control(control).unwrap();
}

/// Two turns on Claude, two on GPT and one on Claude again.
async fn there_and_back(searched: Option<&str>) -> Vec<(Reconciliation, Vec<BaselineTokens>)> {
    let more = |input| Turn::new().text("Fine.").tokens(input, 5);
    let mut agent = session(
        vec![answer(searched).tokens(900, 40), more(9_000), more(9_300)],
        vec![more(130), more(150)],
        |setup| setup,
    );
    let mut turns = Vec::new();
    for turn in 0..5 {
        match turn {
            2 => use_gpt(&mut agent),
            4 => {
                let control = Control::ClearModelOverride {
                    role: "main".into(),
                };
                agent.session_mut().set_control(control).unwrap();
            }
            _ => {}
        }
        let id = ask(&mut agent).await;
        turns.push((reconciled(&agent, id), inspected(&agent, id)));
    }
    turns
}

#[tokio::test]
async fn a_search_counts_only_while_the_provider_that_ran_it_answers() {
    let searched = there_and_back(Some("anthropic")).await;
    let plain = there_and_back(None).await;
    let baseline = |turn: &(Reconciliation, _)| turn.0.prediction.baseline;
    for (turn, (searched, plain)) in searched.iter().zip(&plain).enumerate() {
        let (reconciled, entries) = searched;
        // The inspector adds up to what the request counted. The last entry is
        // the answer to that request.
        let (_, sent) = entries.split_last().unwrap();
        assert_eq!(
            sent.iter().copied().fold(
                BaselineTokens::new(REQUEST_OVERHEAD_TOKENS),
                BaselineTokens::saturating_add
            ),
            reconciled.prediction.baseline,
            "turn {turn}"
        );
        let model = reconciled.prediction.model.as_str();
        match turn {
            0 => {
                // The search came with the answer to this request.
                assert_eq!(model, CLAUDE);
                assert_eq!(baseline(searched), baseline(plain));
            }
            2 | 3 => {
                assert_eq!(model, GPT);
                assert_eq!(baseline(searched), baseline(plain));
                assert_eq!(entries, &plain.1);
            }
            _ => {
                assert_eq!(model, CLAUDE);
                let results = baseline(searched).saturating_sub(baseline(plain));
                assert!(results > BaselineTokens::new(GPT_LIMIT), "{results}");
            }
        }
    }
    // Each model is calibrated by its own last request, which counted the
    // search in the same way.
    for (turn, earlier) in [(1, 0), (3, 2), (4, 1)] {
        let (past, next) = (&searched[earlier].0, &searched[turn].0);
        let observed = InputEstimate {
            estimated: past.reported,
            ..past.prediction.clone()
        };
        assert_eq!(
            next.prediction.estimated,
            observed.at_baseline(next.prediction.baseline),
            "turn {turn}"
        );
    }
}

/// The recorded cost of each transition that has one.
pub(super) fn rebilled(agent: &AgentLoop) -> Vec<u64> {
    let session = agent.session();
    let events = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    events
        .iter()
        .filter_map(|event| event.data["cost"]["tokens_billed_again"].as_u64())
        .collect()
}

#[tokio::test]
async fn an_epoch_for_other_tools_costs_what_its_first_request_counts() {
    let thought = ReasoningBlock {
        binding: Some(ProviderBinding::provider("openai")),
        ..ReasoningBlock::default()
    };
    let more = || Turn::new().text("Fine.").tokens(130, 5);
    let scan = Turn::new().tool_call("scan", "scan", json!({}));
    let mut agent = session(
        vec![answer(Some("anthropic"))],
        vec![scan, more().block(thought), more()],
        hosted_search,
    );
    ask(&mut agent).await;
    use_gpt(&mut agent);
    // The model reads no PDF, so each request holds the text of the scan.
    agent.submit(&Item::text(Role::User, "Go on.")).unwrap();
    assert_eq!(agent.run().await.unwrap().invocations.len(), 2);
    // The thought came from a request that offered hosted search, so no
    // request without the search can replay it.
    let deny = Rule::deny(ToolSelector::name("web_search"));
    agent.scheduler.rules.push(Layer::Session, deny);
    let epoch = agent.session().epoch().unwrap().id;
    let next = ask(&mut agent).await;
    assert_ne!(agent.session().epoch().unwrap().id, epoch);
    let estimated = reconciled(&agent, next).prediction.estimated;
    assert_eq!(rebilled(&agent), [estimated.get()]);
}

#[tokio::test]
async fn a_scope_cut_does_not_bill_again_what_was_never_sent() {
    let mut costs = Vec::new();
    for searched in [Some("openai"), None] {
        let call = |name, input| Turn::new().tool_call(name, name, input);
        let turns = vec![
            answer(searched),
            call("scope_enter", json!({"goal":"Check the forecast"})),
            call("scope_finish", json!({"narrative":"Verified"})),
            Turn::new().text("Done."),
        ];
        let mut agent = session(turns, vec![], |setup| setup.with_scope_tools().unwrap());
        for name in ["scope_enter", "scope_finish"] {
            let allow = Rule::allow(ToolSelector::name(name));
            agent.scheduler.rules.push(Layer::Session, allow);
        }
        ask(&mut agent).await;
        agent.submit(&Item::text(Role::User, "Go on.")).unwrap();
        assert_eq!(agent.run().await.unwrap().invocations.len(), 3);
        costs.push(rebilled(&agent));
    }
    let [searched, plain] = &costs[..] else {
        panic!("two sessions")
    };
    assert_eq!(searched, plain);
    // The cut rebills the answer that the search belongs to.
    let answer = HeuristicEstimator::default().count_text(ANSWER).tokens;
    assert!(plain[0] > answer.get(), "{plain:?}");
}
