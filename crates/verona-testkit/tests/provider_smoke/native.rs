//! Exercise the actual lowering, HTTP clients and response decoders (#298).

use futures::TryStreamExt;
use tokio_util::sync::CancellationToken;
use verona_content::{
    block::ContentBlock,
    item::{Item, Role},
};
use verona_decision::{
    backend::DecisionBackend,
    jev::JevBackend,
    question::{DecisionOption, DecisionQuestion, DecisionState},
    subq::SubqBackend,
};
use verona_provider::{
    adapter::{Credentials, ProviderAdapter},
    event::{ResponseAccumulator, StopReason},
    http::{HttpClient, HttpConfig, ProxyConfig},
    request::{CanonicalRequest, ReasoningControls, RequestItem},
};
use verona_provider_anthropic::client::AnthropicClient;
use verona_provider_compat::gemini::GeminiClient;
use verona_provider_openai::client::OpenAiClient;
use verona_types::secret::Secret;
use verona_types::{BilledTokens, ReasoningEffort};

use super::{Anthropic, Check, Failure, Gemini, INPUT, Jev, OUTPUT, OpenAi, Provider, Subq};

const PROMPTS: [&str; 2] = ["Reply with the word red.", "Reply with the word blue."];
/// An answer to the first prompt.
const ANSWER: &str = "red";

#[expect(
    clippy::map_err_ignore,
    reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
)]
pub(super) async fn exchange(provider: Provider, port: u16, case: usize) -> Check {
    let origin = format!("http://127.0.0.1:{port}");
    let config = HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    };
    let http = || HttpClient::single_request(config.clone()).map_err(|_| Failure::Adapter);
    let client: Box<dyn ProviderAdapter> = match provider {
        Anthropic => Box::new(
            AnthropicClient::with_http(http()?)
                .with_base_url(&origin)
                .map_err(|_| Failure::Adapter)?,
        ),
        OpenAi => Box::new(
            OpenAiClient::with_http(http()?)
                .and_then(|client| client.with_base_url(&format!("{origin}/v1")))
                .map_err(|_| Failure::Adapter)?,
        ),
        Gemini => Box::new(
            GeminiClient::with_config(config)
                .and_then(|client| client.with_base_url(&format!("{origin}/v1beta")))
                .map_err(|_| Failure::Adapter)?,
        ),
        Subq | Jev => return decisions(provider, port, case).await,
    };
    let mut request = CanonicalRequest::new(provider.model());
    // OpenAI's second request is the second turn of a session. The API checks
    // the type of an earlier answer's text (#1260).
    if provider == OpenAi && case == 1 {
        request.items = vec![
            RequestItem::new("earlier", Item::text(Role::User, PROMPTS[0])),
            RequestItem::new("answer", Item::text(Role::Assistant, ANSWER)),
        ];
    }
    request.items.push(RequestItem::new(
        "probe",
        Item::text(Role::User, PROMPTS[case]),
    ));
    request.output.max_output_tokens = Some(BilledTokens::new(OUTPUT.into()));
    if provider == OpenAi {
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::None),
            ..Default::default()
        });
    }
    let lowered = client.lower(&request).map_err(|_| Failure::Adapter)?;
    let mut stream = client.stream(
        lowered,
        Credentials::ApiKey(Secret::new("replay-only")),
        CancellationToken::new(),
    );
    let mut response = ResponseAccumulator::new();
    while let Some(event) = stream.try_next().await.map_err(|_| Failure::Adapter)? {
        response.apply(&event).map_err(|_| Failure::Contract)?;
    }
    let answer = response.finish();
    if !answer.is_complete()
        || answer.stop != Some(StopReason::EndTurn)
        || answer.model != Some(provider.model().into())
        || answer.response_id.as_ref().is_none_or(String::is_empty)
        || !answer
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text(t) if !t.text.trim().is_empty()))
    {
        return Err(Failure::Contract);
    }
    if !(1..=INPUT).contains(&answer.usage.total_input_tokens().get())
        || !(1..=u64::from(OUTPUT)).contains(&answer.usage.output_tokens.unwrap_or_default().get())
    {
        return Err(Failure::Budget);
    }
    Ok(())
}

#[expect(
    clippy::map_err_ignore,
    reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
)]
async fn decisions(provider: Provider, port: u16, case: usize) -> Check {
    let state = DecisionState::builder()
        .section("Card", ["A red circle.", "A blue square."][case])
        .build();
    let mut questions = [
        DecisionQuestion::yes_no("Is the card red?").expect("fixed prompt"),
        DecisionQuestion::choice(
            "Which shape is shown?",
            [
                DecisionOption::new("circle", "A circle"),
                DecisionOption::new("square", "A square"),
            ],
        )
        .expect("fixed options"),
    ];
    questions.rotate_left(case);
    let response = if provider == Subq {
        let backend = SubqBackend::for_replay(port).map_err(|_| Failure::Adapter)?;
        let observation = backend
            .evaluate(&state, &questions, &CancellationToken::new())
            .await;
        let response = observation.result.map_err(|_| Failure::Adapter)?;
        let usage = observation.usage.ok_or(Failure::Contract)?;
        if observation.requested_model != provider.model()
            || observation.returned_model.as_deref() != Some(provider.model())
            || observation.attempts.len() != 1
            || observation.attempts[0].failure.is_some()
        {
            return Err(Failure::Contract);
        }
        if !(1..=INPUT).contains(&u64::from(usage.input_tokens)) || usage.output_tokens != 0 {
            return Err(Failure::Budget);
        }
        response
    } else {
        JevBackend::for_replay(port)
            .map_err(|_| Failure::Adapter)?
            .answer(&state, &questions)
            .await
            .map_err(|_| Failure::Adapter)?
    };
    // The native decoders validate every label, score and question ID. This
    // test never requires the model to have chosen a particular option.
    if response.answers.len() != questions.len() {
        return Err(Failure::Contract);
    }
    Ok(())
}
