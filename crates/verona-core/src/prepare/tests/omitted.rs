//! The count of a request agrees with the body that each adapter made (#1263).

use super::*;
use verona_content::block::{
    Citation, CitationTarget, OpaqueBlock, ProviderBinding, ServerToolCallBlock,
    ServerToolResultBlock, TextBlock, ToolResultBlock,
};
use verona_provider::adapter::Transformation;
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_compat::{chat::ChatClient, gemini::GeminiClient, responses};
use verona_provider_openai::client::OpenAiClient;

/// In each block of [`search`], and in nothing else.
const SEARCHED: &str = "only-the-provider-that-searched-reads-this";
const CITED: &str = "Serde is a framework.";

/// What a search leaves in an answer: the call and its result, a block that
/// Verona does not model, and a thought.
fn search(provider: &BindingNamespace) -> Vec<ContentBlock> {
    let binding = Some(ProviderBinding::provider(provider.clone()));
    let call = ServerToolCallBlock {
        provider: provider.clone(),
        id: "srvtoolu_1".into(),
        name: "web_search".into(),
        input: json!({"query":SEARCHED}),
        caller: None,
    };
    let result = ServerToolResultBlock {
        provider: provider.clone(),
        call_id: call.id.clone(),
        result_type: "web_search_tool_result".into(),
        content: json!([{"type":"web_search_result","title":"Serde",
            "url":"https://serde.rs","encrypted_content":SEARCHED}]),
        caller: None,
    };
    let native = OpaqueBlock {
        binding: binding.clone(),
        ..OpaqueBlock::new(provider.clone(), json!({"type":"note","text":SEARCHED}))
    };
    let thought = ReasoningBlock {
        text: SEARCHED.into(),
        signature: Some("fixture".into()),
        binding,
        ..ReasoningBlock::default()
    };
    vec![call.into(), result.into(), native.into(), thought.into()]
}

/// A conversation with two answers that `provider` searched for. The first one
/// cites a page, and the second one is only the search. With `None`, nobody
/// searched, so there are no citations and no second answer.
fn conversation(provider: Option<&BindingNamespace>) -> Fixture {
    let citation = Citation {
        target: CitationTarget::Url {
            url: "https://serde.rs".into(),
        },
        cited_text: None,
        title: None,
        native: None,
    };
    let cited = ContentBlock::Text(TextBlock {
        text: CITED.into(),
        citations: provider.map(|_| citation).into_iter().collect(),
        native: None,
    });
    let search: Vec<_> = provider.into_iter().flat_map(search).collect();
    let mut fixture = Fixture::new();
    fixture.add(&Item::text(Role::User, "What is Serde?"));
    fixture.add(&Item::assistant([search.clone(), vec![cited]].concat()));
    fixture.add(&Item::text(Role::User, "Look again."));
    if !search.is_empty() {
        fixture.add(&Item::assistant(search));
    }
    fixture.add(&Item::text(Role::User, "And now?"));
    fixture
}

/// Prepares `fixture` and returns the measured size and the body.
fn measured(fixture: &Fixture, adapter: &dyn ProviderAdapter, model: &str) -> (u64, String) {
    let estimator = PerChar::default();
    let hooks = ContextFit::new(&estimator, thresholds(100_000, 100_000));
    let prepared = fixture.prepare_for(model, &hooks, adapter).unwrap();
    let measured = hooks.measurement().unwrap().estimated_tokens;
    let omitted = prepared.lowered.omitted_blocks();
    let costs = RequestCosts::count(&prepared.request, &omitted, &estimator);
    assert_eq!(costs.total_tokens(), BaselineTokens::new(measured));
    let body = String::from_utf8(prepared.lowered.body.to_vec()).unwrap();
    (measured, body)
}

#[test]
fn no_adapter_counts_the_search_of_another_provider() {
    let anthropic = AnthropicClient::new().unwrap();
    let openai = OpenAiClient::new().unwrap();
    let chat = ChatClient::new("lab", "https://example.invalid/v1").unwrap();
    let open = responses::OpenResponsesClient::new("lab", "https://example.invalid/v1").unwrap();
    let gemini = GeminiClient::new().unwrap();
    let cases: [(&dyn ProviderAdapter, &str, &str); 5] = [
        (&anthropic, "claude-opus-4-8", "openai"),
        (&openai, "gpt-5", "anthropic"),
        (&chat, "demo", "anthropic"),
        (&open, "demo", "anthropic"),
        (&gemini, "gemini-3-pro", "anthropic"),
    ];
    for (adapter, model, other) in cases {
        let (searched, body) = measured(&conversation(Some(&other.into())), adapter, model);
        let (plain, _) = measured(&conversation(None), adapter, model);
        assert_eq!(searched, plain, "{model}");
        assert!(!body.contains(SEARCHED), "{model}: {body}");
        // Only the citations of the text are left out, so the text counts.
        assert!(body.contains(CITED), "{model}: {body}");
    }
}

#[test]
fn the_provider_that_searched_counts_the_search() {
    let anthropic = AnthropicClient::new().unwrap();
    let model = "claude-opus-4-8";
    let own = conversation(Some(&"anthropic".into()));
    let (searched, body) = measured(&own, &anthropic, model);
    let (plain, _) = measured(&conversation(None), &anthropic, model);
    // Four blocks in each of the two answers.
    assert_eq!(body.matches(SEARCHED).count(), 8);
    assert!(searched > plain + 8 * SEARCHED.len() as u64);
}

#[test]
fn a_copy_does_not_count_the_bound_blocks_that_it_does_not_replay() {
    let thought = ReasoningBlock {
        text: SEARCHED.into(),
        signature: Some("fixture".into()),
        binding: Some(ProviderBinding::provider("anthropic")),
        ..ReasoningBlock::default()
    };
    let anthropic = AnthropicClient::new().unwrap();
    let size = |copy: bool| {
        let mut fixture = Fixture::new();
        fixture.add(&Item::text(Role::User, "What is Serde?"));
        let answer = Item::assistant(vec![thought.clone().into(), ContentBlock::text(CITED)]);
        let source = copy.then(|| EntryRef {
            session_id: fixture.session_id,
            entry_id: fixture.ids.next_id(),
        });
        fixture.content_from(&answer, source.into_iter().collect());
        fixture.add(&Item::text(Role::User, "And now?"));
        measured(&fixture, &anthropic, "claude-opus-4-8").0
    };
    assert_eq!(size(false), size(true) + SEARCHED.len() as u64);
}

#[test]
fn a_request_that_fits_without_another_providers_search_is_not_refused() {
    let openai = OpenAiClient::new().unwrap();
    let fixture = conversation(Some(&"anthropic".into()));
    let (size, _) = measured(&conversation(None), &openai, "gpt-5");
    let estimator = PerChar::default();
    for (budget, fits) in [(size, true), (size - 1, false)] {
        let hooks = ContextFit::new(&estimator, thresholds(budget, budget));
        let prepared = fixture.prepare_for("gpt-5", &hooks, &openai);
        assert_eq!(prepared.is_ok(), fits, "{prepared:?}");
    }
}

/// Keeps the lowered request that the fit check gets.
#[derive(Default)]
struct Seen(RefCell<Option<LoweredRequest>>);

impl PrepareHooks for Seen {
    fn check_fit(
        &self,
        _path: &Path,
        _request: &CanonicalRequest,
        lowered: &LoweredRequest,
        _capabilities: &Capabilities,
    ) -> Result<(), FitFailure> {
        *self.0.borrow_mut() = Some(lowered.clone());
        Ok(())
    }
}

#[test]
fn the_fit_check_gets_the_changes_that_preparation_made_itself() {
    let scan = DocumentBlock {
        source: MediaSource::Base64 {
            media_type: MediaType::APPLICATION_PDF,
            data: "JVBERi0=".into(),
        },
        title: None,
        context: None,
        enable_citations: false,
    };
    let mut fixture = Fixture::new();
    fixture.add(&Item::text(Role::User, "Read the page."));
    let call = ToolCallBlock::new("read", "read", json!({}));
    fixture.add(&Item::assistant(vec![call.into()]));
    let result = ToolResultBlock::new("read", vec![ContentBlock::Document(scan)]);
    fixture.add(&Item::user(vec![result.into()]));
    let seen = Seen::default();
    let openai = OpenAiClient::new().unwrap();
    let prepared = fixture.prepare_for("gpt-5", &seen, &openai).unwrap();
    // The model reads no PDF, so preparation sends the text of it.
    let changes = &prepared.lowered.transformations;
    let converted = |change: &Transformation| matches!(change.change, Change::Converted { .. });
    assert!(changes.iter().any(converted), "{changes:?}");
    assert_eq!(seen.0.take(), Some(prepared.lowered));
}
