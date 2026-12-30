//! Resolve ordinary and observational roles through the production registry (#268).

use super::*;
use verona_catalog::model::Catalog;
use verona_config::{
    layer::{Layer, LayerData},
    load::Config,
    schema::Schema,
};
use verona_decision::subq::SubqConfig;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{ErrorDetail, LowerError, ProtocolError, ProviderError},
    event::{StopReason, Usage},
    ratelimit::RateLimitError,
    request::{CanonicalRequest, ToolChoice},
};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_types::BilledTokens;
use verona_types::secret::Secret;

const SETTINGS: &str = r#"
[decision.points.route]
policy_id = "pol_route.suggest@2"
policy = {mode="cascade",threshold=0.8}
role = "judge"
prompt_version = "compare-v1"
timeout_ms = 4000

[roles.judge]
kind = "decision"
fallback = "reader"

[roles.reader]
kind = "llm"

[providers.priority]
global = ["language","local","subq"]
roles = {judge = ["subq","local"]}

[providers.subq.roles.judge]
model = "subq-snap-1.3"

[providers.local.roles.judge]
model = "narrow"

[providers.language.roles.reader]
model = "reader-v1"
params = { max_output_tokens = 64 }
"#;

fn host(text: &str) -> Config {
    // A project must not be able to redirect the role, model or fallback.
    let project = r#"
[decision.points.route]
role = "reader"
[providers.language.roles.reader]
model = "other"
[providers.priority.roles]
judge = ["local"]
"#;
    Config::from_layers(
        Schema::builtin(),
        vec![
            LayerData::from_toml(Layer::User, "user.toml", text).unwrap(),
            LayerData::from_toml(Layer::Project, "project.toml", project).unwrap(),
        ],
    )
    .unwrap()
}

fn language(turn: Turn) -> (RoleProviders, Arc<ScriptedProvider>) {
    let model = Arc::new(ScriptedProvider::new(Script::new().turn(turn)));
    let mut providers = RoleProviders::new(Catalog::default());
    providers.register(
        "language",
        Arc::<ScriptedProvider>::clone(&model),
        Credentials::ApiKey(Secret::new("fixture-credential")),
    );
    (providers, model)
}

fn first_request(session: &Session) -> Request {
    let Record::Prepared { request } = records(session).unwrap().remove(0).1 else {
        panic!("expected a preparation")
    };
    *request
}

#[tokio::test]
async fn missing_decision_providers_use_the_configured_language_role_and_freeze_it() {
    let (providers, model) = language(
        Turn::new()
            .reasoning("private reasoning [0,1]")
            .text("[0.85,0.15]")
            .usage(Usage {
                input_tokens: Some(BilledTokens::new(51)),
                output_tokens: Some(BilledTokens::new(6)),
                ..Usage::default()
            }),
    );
    let registry = Registry::from_config_with_roles(&host(SETTINGS), [], providers).unwrap();
    let mut session = fixture();
    let work = registry
        .prepare(&mut session, &ROUTE, &Subject::Session, question())
        .unwrap();
    let request = first_request(&session);
    assert_eq!(model.requests().len(), 0);
    assert_eq!(request.config.role.as_ref().unwrap().as_str(), "judge");
    assert_eq!(request.model, Some("reader-v1".into()));
    let Some(RoleResolution::Selected {
        served_by,
        provider,
        trace,
        language: Some(frozen),
        ..
    }) = request.resolution
    else {
        panic!("expected a language fallback")
    };
    assert_eq!(served_by.as_str(), "reader");
    assert_eq!(provider.as_str(), "language");
    assert_eq!(
        trace
            .skipped()
            .map(|(_, p, _)| p.as_str())
            .collect::<Vec<_>>(),
        ["subq", "local"]
    );
    assert!(frozen.registration.is_some());
    let result = work
        .run(&CancellationToken::new())
        .await
        .unwrap()
        .commit(&mut session, &Subject::Session)
        .unwrap();
    assert_eq!(result.answer().unwrap().top(), "yes");
    assert_eq!(result.observation.returned_model, Some("reader-v1".into()));
    assert_eq!(result.observation.tokens, Some((51, 6)));
    assert_eq!(model.requests()[0].body.as_ref(), frozen.body);
    let sent = &model.canonical_requests()[0];
    assert_eq!(sent.preamble.tools.len(), 0);
    assert_eq!(sent.tool_choice, ToolChoice::None);
    assert_eq!(sent.output.max_output_tokens, Some(BilledTokens::new(64)));
    let body = String::from_utf8(frozen.body).unwrap();
    assert!(body.contains("Compare the two drawings"));
    assert!(body.contains("first drawing complete"));
    assert!(!body.contains("fixture-credential"));
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    let all = records(&reopened).unwrap();
    assert_eq!(all, records(&session).unwrap());
    let recorded = serde_json::to_string(&all).unwrap();
    assert!(!recorded.contains("fixture-credential"));
    assert!(!recorded.contains("private reasoning"));
    assert_eq!(model.requests().len(), 1);
}

#[tokio::test]
async fn priority_and_exact_model_availability_choose_the_registered_backend() {
    for (order, winner) in [
        (r#"["subq","local"]"#, "subq"),
        (r#"["local","subq"]"#, "local"),
    ] {
        let settings = SETTINGS.replace(r#"["subq","local"]"#, order);
        let subq =
            Arc::new(ScriptedBackend::new("subq/subq-snap-1.3").then_answer(vec![yes(0.79)]));
        let local = Arc::new(ScriptedBackend::new("local/narrow").then_answer(vec![yes(0.79)]));
        let (providers, model) = language(Turn::new().text("[0.99,0.01]"));
        let registry = Registry::from_config_with_roles(
            &host(&settings),
            [
                Backend::Portable(Arc::<ScriptedBackend>::clone(&local)),
                Backend::Portable(Arc::<ScriptedBackend>::clone(&subq)),
            ],
            providers,
        )
        .unwrap();
        let mut session = fixture();
        let result = consult(&mut session, &registry, question()).await;
        assert_eq!(result.disposition, Disposition::BelowThreshold);
        assert!(result.answer().is_none());
        assert_eq!(model.requests().len(), 0);
        assert_eq!(subq.calls().len(), usize::from(winner == "subq"));
        assert_eq!(local.calls().len(), usize::from(winner == "local"));
        let Some(RoleResolution::Selected {
            served_by,
            provider,
            language,
            ..
        }) = first_request(&session).resolution
        else {
            panic!("expected a decision choice")
        };
        assert_eq!(served_by.as_str(), "judge");
        assert_eq!(provider.as_str(), winner);
        assert!(language.is_none());
    }
    // The registered model is the wrong revision. A different registration on
    // the same provider must never answer under the requested model's identity.
    let wrong = Arc::new(ScriptedBackend::new("subq/other"));
    let registry = Registry::from_config(
        &host(SETTINGS),
        [Backend::Portable(Arc::<ScriptedBackend>::clone(&wrong))],
    )
    .unwrap();
    let mut session = fixture();
    let result = consult(&mut session, &registry, question()).await;
    assert_eq!(result.disposition, Disposition::Unavailable);
    assert_eq!(wrong.calls().len(), 0);
    let Some(RoleResolution::Unavailable { trace }) = first_request(&session).resolution else {
        panic!("expected unavailable decision");
    };
    assert!(
        trace
            .to_string()
            .contains("no decision backend registered for subq/subq-snap-1.3")
    );
}

#[tokio::test]
async fn a_request_without_a_model_round_trips_to_the_same_json() {
    // No registered backend serves the role, so the request names no model.
    let wrong = Arc::new(ScriptedBackend::new("subq/other"));
    let registry = Registry::from_config(&host(SETTINGS), [Backend::Portable(wrong)]).unwrap();
    let mut session = fixture();
    consult(&mut session, &registry, question()).await;
    let request = first_request(&session);
    assert!(matches!(
        request.resolution,
        Some(RoleResolution::Unavailable { .. })
    ));
    assert_eq!(request.model, None);
    let text = serde_json::to_string(&request).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(value.get("model").is_none());
    let back: Request = serde_json::from_str(&text).unwrap();
    assert_eq!(back, request);
    assert_eq!(serde_json::to_string(&back).unwrap(), text);
}

#[test]
fn ordinary_provider_defaults_cannot_masquerade_as_decision_models() {
    // A language transport can serve the fallback through its default preference.
    // Its unknown model cannot serve the initial, unconstrained decision role.
    let config = SETTINGS
        .replace(r#"["subq","local"]"#, r#"["language"]"#)
        .replace(
            "[providers.language.roles.reader]",
            "[providers.language.default]",
        )
        .replace("reader-v1", "claude-haiku-4-5");
    let mut providers = RoleProviders::new(Catalog::default());
    providers.register(
        "language",
        Arc::new(verona_provider_anthropic::client::AnthropicClient::new().unwrap()),
        Credentials::None,
    );
    let registry = Registry::from_config_with_roles(&host(&config), [], providers).unwrap();
    let mut session = fixture();
    // Only lower the ordinary request, never dispatch it.
    let _prepared = registry
        .prepare(&mut session, &ROUTE, &Subject::Session, question())
        .unwrap();
    let Some(RoleResolution::Selected {
        served_by,
        trace,
        language: Some(frozen),
        ..
    }) = first_request(&session).resolution
    else {
        panic!("expected prepared language request")
    };
    assert_eq!(served_by.as_str(), "reader");
    assert!(
        trace
            .to_string()
            .contains("no decision backend registered for language/claude-haiku-4-5")
    );
    let body: serde_json::Value = serde_json::from_slice(&frozen.body).unwrap();
    assert_eq!(body["model"], "claude-haiku-4-5");
    assert_eq!(body["max_tokens"], 64);
    assert!(body.get("tools").is_none());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    #[test]
    fn approval_fallback_must_stay_within_the_decision_roles(depth in 1_usize..24) {
        use std::fmt::Write as _;
        let mut text = SETTINGS.replace("points.route","points.approval_assessment")
            .replace("cascade","assist")
            .replace("timeout_ms = 4000","timeout_ms = 4000\nshadow = true")
            .replace("fallback = \"reader\"", "fallback = \"next0\"");
        for i in 0..depth {
            writeln!(text, "\n[roles.next{i}]\nkind=\"decision\"\nfallback=\"next{}\"",i+1).unwrap();
        }
        writeln!(text, "[roles.next{depth}]\nkind=\"decision\"").unwrap();
        prop_assert!(validate_config(&host(&text)).is_ok());
        text.push_str("fallback=\"reader\"\n");
        prop_assert!(validate_config(&host(&text)).is_err());
    }
}

#[test]
fn native_snap_registration_resolves_without_sending_a_request() {
    let backend = SubqBackend::new(SubqConfig::default(), Secret::new("unused-fixture")).unwrap();
    let registry =
        Registry::from_config(&host(SETTINGS), [Backend::Snap(Arc::new(backend))]).unwrap();
    let mut session = fixture();
    let work = registry
        .prepare(&mut session, &ROUTE, &Subject::Session, question())
        .unwrap();
    assert!(matches!(work.call, Call::Decision(Backend::Snap(_))));
    let request = first_request(&session);
    assert_eq!(request.model, Some(MODEL.into()));
    assert!(
        matches!(request.resolution,Some(RoleResolution::Selected{backend,..}) if backend == format!("subq/{MODEL}"))
    );
    assert_eq!(records(&session).unwrap().len(), 1);
}

#[tokio::test]
async fn a_refused_or_unusable_snap_answer_logs_why_the_backend_gives_up() {
    use crate::diagnostics::tests::{not_retryable, observe_retries};
    use verona_decision::{question::DecisionState, subq::SubqFailure};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    const PRIVATE: &str = "synthetic-private";
    let state = DecisionState::builder().section("Log", PRIVATE).build();
    let questions = [DecisionQuestion::yes_no("Did it pass?").unwrap()];
    // The backend stops reading a reply that is over its limit.
    let oversized = PRIVATE.repeat(1 << 18);
    for (status, body, failure) in [
        (401, PRIVATE, SubqFailure::Unauthorized),
        (402, PRIVATE, SubqFailure::InsufficientCredits),
        (403, PRIVATE, SubqFailure::Forbidden),
        (200, PRIVATE, SubqFailure::InvalidResponse),
        (200, &oversized, SubqFailure::InvalidResponse),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let backend = SubqBackend::for_replay(server.address().port()).unwrap();
        let check = observe_retries();
        let seen = backend
            .evaluate(&state, &questions, &CancellationToken::new())
            .await;
        check(&[not_retryable(1)], &[PRIVATE]);
        assert_eq!(seen.result, Err(failure));
    }
}

#[tokio::test]
async fn language_requires_unit_mass_and_keeps_the_original_wire_scores() {
    for (total, accepted) in [
        (0.999_999_999_f64.next_down(), false),
        (0.999_999_999, true),
        (1.000_000_001_f64.next_down(), true),
        (1.000_000_001, false),
    ] {
        let wire = json!([total / 2.0, total / 2.0]);
        let (providers, model) = language(Turn::new().text(wire.to_string()));
        let registry = Registry::from_config_with_roles(&host(SETTINGS), [], providers).unwrap();
        let mut session = fixture();
        let result = consult(&mut session, &registry, question()).await;
        model.assert_finished();
        let reopened = Session::open(session.env().clone(), session.id()).unwrap();
        assert_eq!(records(&reopened).unwrap(), records(&session).unwrap());
        // Even a valid tie is below the cascade's confidence threshold.
        assert!(result.answer().is_none());
        if accepted {
            assert_eq!(result.observation.status, Status::Answered);
            assert_eq!(result.observation.wire, Some(wire));
            let response = result.observation.response.unwrap();
            assert_eq!(response.answers[0].probability("yes"), Some(0.5));
        } else {
            assert_eq!(result.observation.status, Status::Invalid);
            assert!(result.observation.wire.is_none());
            assert!(result.observation.response.is_none());
        }
    }
}

#[tokio::test]
async fn malformed_language_answers_and_tool_proposals_remain_inert() {
    for turn in [
        Turn::new().text("[0.8,0.8]"),
        Turn::new().text("[1.0]"),
        Turn::new().text("yes"),
        Turn::new().reasoning("[1,0]"),
        Turn::new().text("[1,0]").text("[0,1]"),
        Turn::new().text("[1,0]").model("other"),
        Turn::new()
            .text("[1,0]")
            .tool_call("call", "write", json!({"path":"report"})),
        Turn::new().tool_call("call", "write", json!({"path":"report"})),
    ] {
        let (providers, model) = language(turn);
        let registry = Registry::from_config_with_roles(&host(SETTINGS), [], providers).unwrap();
        let mut session = fixture();
        let before = session.state().clone();
        let result = consult(&mut session, &registry, question()).await;
        assert_eq!(result.observation.status, Status::Invalid);
        assert!(result.answer().is_none());
        let subject = Subject::Tool {
            invocation_id: None,
            operation_id: session.next_id(),
            cwd: "/project".into(),
            call: ToolCallBlock::new("call", "read", json!({"path":"notes"})),
        };
        let result = registry
            .consult(
                &mut session,
                &ROUTE,
                &subject,
                question(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.observation.status, Status::Skipped);
        assert!(result.answer().is_none());
        assert_eq!(model.requests().len(), 1);
        assert_eq!(session.state().operations, before.operations);
        assert_eq!(session.state().grants, before.grants);
        assert_eq!(session.state().controls, before.controls);
    }
}

#[tokio::test]
async fn language_answers_that_end_on_a_stop_sequence_are_validated_like_finished_turns() {
    let settings = SETTINGS.replace(
        "params = { max_output_tokens = 64 }",
        r#"params = { max_output_tokens = 64, stop_sequences = ["END"] }"#,
    );
    let stopped = || StopReason::StopSequence {
        sequence: Some("END".into()),
    };
    for (turn, answered) in [
        (Turn::new().text("[0.99,0.01]").stop(stopped()), true),
        (
            Turn::new()
                .text("[0.99,0.01]")
                .stop(StopReason::StopSequence { sequence: None }),
            true,
        ),
        // The stop sequence cut the array short.
        (Turn::new().text("[0.99,").stop(stopped()), false),
        (Turn::new().text("[0.99,0.01").stop(stopped()), false),
        // Only a finished turn counts: the output limit cut this one short.
        (
            Turn::new()
                .text("[0.99,0.01]")
                .stop(StopReason::MaxOutputTokens),
            false,
        ),
    ] {
        let (providers, model) = language(turn);
        let registry = Registry::from_config_with_roles(&host(&settings), [], providers).unwrap();
        let mut session = fixture();
        let before = session.state().clone();
        let result = consult(&mut session, &registry, question()).await;
        assert_eq!(model.requests().len(), 1);
        assert_eq!(model.canonical_requests()[0].output.stop_sequences, ["END"]);
        if answered {
            assert_eq!(result.observation.status, Status::Answered);
            assert_eq!(result.observation.wire, Some(json!([0.99, 0.01])));
            assert_eq!(result.observation.returned_model, Some("reader-v1".into()));
            assert_eq!(result.answer().unwrap().top(), "yes");
        } else {
            assert_eq!(result.observation.status, Status::Invalid);
            assert!(result.observation.wire.is_none());
            assert!(result.answer().is_none());
        }
        assert_eq!(session.state().operations, before.operations);
        assert_eq!(session.state().grants, before.grants);
        assert_eq!(session.state().controls, before.controls);
    }
}

#[tokio::test]
async fn assessment_has_no_language_fallback_or_authority() {
    let unsafe_chain = SETTINGS
        .replace("points.route", "points.approval_assessment")
        .replace("cascade", "assist")
        .replace("timeout_ms = 4000", "timeout_ms = 4000\nshadow = true");
    let indirect = unsafe_chain.replace(
        "fallback = \"reader\"",
        "fallback = \"backup\"\n[roles.backup]\nkind = \"decision\"\nfallback = \"reader\"",
    );
    for invalid in [
        unsafe_chain.clone(),
        indirect,
        SETTINGS.replace("role = \"judge\"", "role = \"reader\""),
        SETTINGS.replace("role = \"judge\"", "role = \"missing\""),
        SETTINGS.replace("role = \"judge\"", "role = \"judge\"\nbackend = \"rules\""),
    ] {
        let config = host(&invalid);
        assert!(validate_config(&config).is_err());
        assert!(Registry::from_config(&config, []).is_err());
    }
    let safe = unsafe_chain.replace("fallback = \"reader\"", "");
    assert!(validate_config(&host(&safe)).is_ok());
    for confidence in [None, Some(0.1), Some(0.99)] {
        let backends = confidence.map(|v| {
            Backend::Portable(Arc::new(
                ScriptedBackend::new("local/narrow").then_answer(vec![yes(v)]),
            ))
        });
        let (providers, model) = language(Turn::new().text("[1,0]"));
        let registry = Registry::from_config_with_roles(&host(&safe), backends, providers).unwrap();
        let mut session = fixture();
        let before = session.state().clone();
        let result = registry
            .consult(
                &mut session,
                &APPROVAL_ASSESSMENT,
                &Subject::Session,
                question(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.disposition,
            if confidence.is_some() {
                Disposition::Shadow
            } else {
                Disposition::Unavailable
            }
        );
        assert!(result.answer().is_none());
        assert_eq!(model.requests().len(), 0);
        assert_eq!(session.state().grants, before.grants);
        assert_eq!(session.state().operations, before.operations);
        assert_eq!(session.state().controls, before.controls);
    }
}

/// Lowers no request.
#[derive(Debug)]
struct Refusing {
    inner: ScriptedProvider,
    error: LowerError,
}

impl ProviderAdapter for Refusing {
    fn info(&self) -> AdapterInfo {
        self.inner.info()
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        self.inner.capabilities(model)
    }

    fn dialect(&self, model: &ModelId) -> WireDialect {
        self.inner.dialect(model)
    }

    fn lower(&self, _: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        Err(self.error.clone())
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        self.inner.stream(request, credentials, cancel)
    }
}

/// Only a shape that the provider cannot express is unsupported. A request
/// that Verona built wrongly or could not encode is invalid (#791).
#[tokio::test]
async fn a_language_request_that_cannot_be_prepared_records_why() {
    let unsupported = LowerError::Unsupported {
        what: "private".into(),
    };
    let protocol = LowerError::Protocol(vec![ProtocolError::EmptyItem {
        at: "decision-question".into(),
    }]);
    let encode = LowerError::Encode {
        message: "private".into(),
    };
    for (error, status) in [
        (unsupported, Status::Unsupported),
        (protocol, Status::Invalid),
        (encode, Status::Invalid),
    ] {
        let mut providers = RoleProviders::new(Catalog::default());
        let inner = ScriptedProvider::new(Script::new());
        let adapter = Arc::new(Refusing {
            inner,
            error: error.clone(),
        });
        providers.register("language", adapter, Credentials::None);
        let registry = Registry::from_config_with_roles(&host(SETTINGS), [], providers).unwrap();
        let result = consult(&mut fixture(), &registry, question()).await;
        assert_eq!(result.observation.status, status, "{error:?}");
        assert!(result.answer().is_none());
        assert!(!format!("{result:?}").contains("private"), "{result:?}");
    }

    // The role's own parameter has the wrong type.
    let settings = SETTINGS.replace("max_output_tokens = 64", "max_output_tokens = \"many\"");
    let (providers, model) = language(Turn::new().text("[0.9,0.1]"));
    let registry = Registry::from_config_with_roles(&host(&settings), [], providers).unwrap();
    let result = consult(&mut fixture(), &registry, question()).await;
    assert_eq!(result.observation.status, Status::Invalid);
    assert_eq!(model.requests().len(), 0);
}

/// A failed answer keeps the kind of the failure, and never the provider's
/// text (#791).
#[tokio::test]
async fn a_language_answer_that_fails_records_what_kind_of_failure_it_was() {
    let detail = || ErrorDetail::new("private");
    let limited = || ProviderError::RateLimited {
        detail: detail(),
        retry_after: None,
        should_retry: None,
    };
    let server = |code: Option<&str>| ProviderError::Server {
        detail: ErrorDetail {
            code: code.map(str::to_owned),
            ..detail()
        },
        should_retry: None,
    };
    let interrupted = |error| Turn::new().text("[0.9,0.1]").interrupt_after(2, error);
    for (turn, status) in [
        (Turn::error(limited()), Status::RateLimited),
        (
            Turn::error(RateLimitError::WaitExpired(Duration::ZERO).into()),
            Status::RateLimited,
        ),
        (
            Turn::error(ProviderError::Overloaded {
                detail: detail(),
                retry_after: None,
                should_retry: None,
            }),
            Status::Overloaded,
        ),
        (Turn::error(ProviderError::Auth(detail())), Status::Account),
        (
            Turn::error(server(Some("insufficient_quota"))),
            Status::Account,
        ),
        (
            Turn::error(ProviderError::InvalidRequest(ErrorDetail {
                status: Some(400),
                ..detail()
            })),
            Status::Unsupported,
        ),
        (
            Turn::error(ProviderError::InvalidRequest(detail())),
            Status::Invalid,
        ),
        (
            Turn::error(ProviderError::ContextTooLong(detail())),
            Status::Unsupported,
        ),
        (
            Turn::error(ProviderError::malformed_stream("private", None)),
            Status::Invalid,
        ),
        (
            Turn::error(ProviderError::Network {
                detail: detail(),
                should_retry: None,
            }),
            Status::Unavailable,
        ),
        (Turn::error(server(None)), Status::Unavailable),
        (Turn::error(ProviderError::Cancelled), Status::Cancelled),
        // The status comes from what interrupted the answer.
        (interrupted(limited()), Status::RateLimited),
        (
            interrupted(ProviderError::malformed_stream("private", None)),
            Status::Invalid,
        ),
    ] {
        let (providers, model) = language(turn);
        let registry = Registry::from_config_with_roles(&host(SETTINGS), [], providers).unwrap();
        let mut session = fixture();
        let result = consult(&mut session, &registry, question()).await;
        assert_eq!(result.observation.status, status);
        assert!(result.answer().is_none());
        assert_eq!(model.requests().len(), 1);
        assert!(!format!("{result:?}").contains("private"), "{result:?}");
        assert_eq!(records(&session).unwrap().len(), 2);
    }
}
