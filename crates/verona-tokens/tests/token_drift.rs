//! Compare single-message offline estimates to the actual count transport (#245).
//! The live test requires explicit opt-in. Every other test uses local fixtures.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the opt-in live test reads its key and report files from the environment"
)]

use std::{env, fs::OpenOptions, io::Write, time::Duration};

use proptest::prelude::*;
use serde_json::json;
use tokio::time::timeout;
use verona_provider::{
    adapter::Credentials,
    http::{HttpClient, HttpConfig, ProxyConfig},
};
use verona_provider_anthropic::client::AnthropicClient;
use verona_tokens::{
    ctok::ClaudeEstimator,
    endpoint::InputEstimate,
    estimator::{CountMessage, CountRequest, TokenEstimator},
};
use verona_types::secret::Secret;
use verona_types::{BilledTokens, ModelId};

use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path},
};

const MAX_MODELS: usize = 20;
const CORPUS: [(&str, &str); 4] = [
    (
        "prose",
        "We are moving the archive on Tuesday. Notify support before switching the search index, and keep the previous snapshot until the new service has passed the checks.",
    ),
    (
        "code",
        r#"use std::collections::BTreeMap;

fn counts(input: &str) -> BTreeMap<String, usize> {
    let mut result = BTreeMap::new();
    for word in input.split_whitespace() {
        let key = word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        if !key.is_empty() {
            *result.entry(key).or_default() += 1;
        }
    }
    result
}

#[test]
fn ignores_outer_punctuation() {
    let out = counts("Berries, berries!  One two one ...");
    assert_eq!(out.get("berries"), Some(&2));
    assert_eq!(out.len(), 3);
}
"#,
    ),
    (
        "unicode",
        "Café and Cafe\u{301} — 東京の朝。ابحث عن الملف. नमस्ते दुनिया 🌍\n1️⃣ 2️⃣ 3️⃣  Ελληνικά · Київ · 서울",
    ),
    (
        "spacing",
        "  first\tsecond\r\n\n    ./src/main.rs:123:9\n[00:01:02.003] 000123_456_789  a+b=c? x=1&y=2\n{\"value\": [true, false, null]}\n",
    ),
];

// Run once for every non-deprecated ID shipped with Verona. Never allow
// user catalog overrides, account lists or aliases to inflate the budget.
fn models() -> Result<Vec<String>, &'static str> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the catalog is part of this build, and its own tests say what is wrong with it"
    )]
    let catalog =
        verona_catalog::snapshot::bundled().map_err(|_| "cannot read the bundled catalog")?;
    let mut ids = catalog
        .models()
        .filter(|m| m.provider.as_str() == "anthropic" && !m.is_deprecated())
        .map(|m| m.id.as_str().to_owned())
        .collect::<Vec<_>>();
    ids.sort();
    if ids.is_empty()
        || ids.len() > MAX_MODELS
        || ids.iter().any(|id| {
            !id.starts_with("claude-")
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        })
    {
        return Err("review the Claude model list and drift-check budget");
    }
    Ok(ids)
}

#[derive(Debug, Default)]
struct Report {
    markdown: String,
    drift: bool,
    incomplete: bool,
}

impl Report {
    fn verdict(&self) -> Result<(), &'static str> {
        match (self.drift, self.incomplete) {
            (true, true) => Err("token drift detected and some counts unavailable"),
            (true, false) => Err("token drift detected"),
            (false, true) => Err("token count comparison incomplete"),
            (false, false) => Ok(()),
        }
    }

    fn record(
        &mut self,
        model: &str,
        sample: &str,
        estimate: Option<&InputEstimate>,
        count: Option<u64>,
    ) {
        use std::fmt::Write as _;
        let row = match (estimate, count) {
            (Some(prediction), Some(measured)) if measured > 0 => {
                // The count endpoint answers in the provider's own units.
                let result = prediction.reconcile(
                    BilledTokens::new(measured),
                    BilledTokens::new(margin(measured)),
                );
                self.drift |= result.outside_margin;
                let status = if result.outside_margin { "drift" } else { "ok" };
                format!(
                    "{} | {} | {measured} | {} | {} | {status}",
                    prediction.family, prediction.estimated, result.absolute_error, result.margin
                )
            }
            (Some(prediction), _) => {
                self.incomplete = true;
                format!(
                    "{} | {} | — | — | — | count unavailable",
                    prediction.family, prediction.estimated
                )
            }
            (None, _) => {
                self.incomplete = true;
                "— | — | — | — | — | offline estimator unavailable".into()
            }
        };
        writeln!(self.markdown, "| {model} | {sample} | {row} |").expect("write string");
    }
}

// An absolute floor avoids flagging tiny one-token differences in short
// messages. For longer samples allow exactly five percent, rounded down.
fn margin(reference: u64) -> u64 {
    (reference / 20).max(2)
}

async fn measure(client: &AnthropicClient, credentials: &Credentials, ids: &[String]) -> Report {
    let mut report = Report {
        markdown: "## Claude token drift\n\n| Model | Case | Family | Offline | Endpoint | Absolute error | Allowed | Status |\n| --- | --- | --- | ---: | ---: | ---: | ---: | --- |\n".into(),
        ..Report::default()
    };
    for name in ids {
        let Some(offline) = ClaudeEstimator::for_model(&verona_types::ANTHROPIC_ADAPTER, name)
        else {
            report.record(name, "all", None, None);
            continue;
        };
        let model = ModelId::new(name);
        let endpoint = client.token_estimator(&model, credentials);
        for (sample, text) in CORPUS {
            let tokens = offline.count_user_message(text).tokens;
            let estimate = InputEstimate {
                provider: "anthropic".into(),
                model: model.clone(),
                family: offline.family().clone(),
                preamble_override: None,
                baseline: tokens,
                estimated: tokens.as_uncalibrated_billed(),
            };
            let input = CountRequest {
                model: model.clone(),
                system: None,
                messages: vec![CountMessage {
                    role: "user".into(),
                    text: text.into(),
                }],
                tools: vec![],
            };
            // Never include a provider error body or credentials in a report.
            let count = match timeout(Duration::from_secs(10), endpoint.count_request(&input)).await
            {
                Ok(Ok(Some(value))) if value.is_exact() => Some(value.tokens.get()),
                _ => None,
            };
            report.record(name, sample, Some(&estimate), count);
        }
    }
    report
}

fn publish(file: &str, contents: &str) -> Result<(), &'static str> {
    if let Some(path) = env::var_os(file) {
        #[expect(
            clippy::map_err_ignore,
            reason = "the runner's own file, and the test fails with a fixed text"
        )]
        let mut writer = OpenOptions::new()
            .append(true)
            .open(path)
            .map_err(|_| "cannot open Actions report")?;
        writeln!(writer, "{contents}").map_err(|_| "cannot write Actions report")?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires explicit token drift opt-in and an Anthropic count API key"]
async fn scheduled_token_drift() -> Result<(), &'static str> {
    if !verona_testkit::env::flag("VERONA_TOKEN_DRIFT_LIVE") {
        return Err("set VERONA_TOKEN_DRIFT_LIVE=1 to authorize live reference counts");
    }
    let key = env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing ANTHROPIC_API_KEY")?;
    let ids = models()?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the test holds a key and its log is public, so it fails with a fixed text"
    )]
    let http = HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .map_err(|_| "cannot initialize count client")?;
    let client = AnthropicClient::with_http(http);
    let report = measure(&client, &Credentials::ApiKey(Secret::new(key)), &ids).await;
    println!("{}", report.markdown);
    publish("GITHUB_STEP_SUMMARY", &report.markdown)?;
    publish("GITHUB_OUTPUT", &format!("drift={}", report.drift))?;
    report.verdict()
}

const DUMMY: &str = "offline-token-count-fixture";

async fn fixture(ids: &[String], response: impl Fn(u64, usize) -> ResponseTemplate) -> Report {
    let server = MockServer::start().await;
    let http = HttpClient::single_request(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("single-attempt HTTP client");
    let client = AnthropicClient::with_http(http)
        .with_base_url(&server.uri())
        .expect("mock endpoint");
    let mut expected = 0;
    for name in ids {
        let Some(offline) = ClaudeEstimator::for_model(&verona_types::ANTHROPIC_ADAPTER, name)
        else {
            continue;
        };
        for (i, (_, text)) in CORPUS.iter().enumerate() {
            Mock::given(method("POST"))
                .and(path("/v1/messages/count_tokens"))
                .and(header("x-api-key", DUMMY))
                .and(body_json(json!({
                    "model":name, "messages":[{"role":"user","content":text}]
                })))
                .respond_with(response(offline.count_user_message(text).tokens.get(), i))
                .expect(1)
                .mount(&server)
                .await;
            expected += 1;
        }
    }
    let report = measure(&client, &Credentials::ApiKey(Secret::new(DUMMY)), ids).await;
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("captured traffic")
            .len(),
        expected
    );
    server.verify().await;
    assert!(!report.markdown.contains(DUMMY));
    report
}

fn reference(tokens: u64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"input_tokens":tokens}))
}

#[tokio::test]
async fn every_bundled_model_gets_one_framed_request_per_sample() {
    let ids = models().expect("bundled catalog");
    assert!(ids.windows(2).all(|p| p[0] < p[1]));
    let report = fixture(&ids, |tokens, _| reference(tokens)).await;
    report.verdict().expect("exact counts for current models");
    for model in &ids {
        for (sample, _) in CORPUS {
            let start = format!("| {model} | {sample} |");
            let row = report
                .markdown
                .lines()
                .find(|line| line.starts_with(&start))
                .expect("model and sample in report");
            assert!(row.contains(" | 0 | ") && row.ends_with(" | ok |"), "{row}");
        }
    }
}

#[tokio::test]
async fn drift_is_separate_from_unavailable_evidence() {
    let ids = ["claude-opus-4-7".to_owned()];
    let drift = fixture(&ids, |tokens, i| {
        reference(if i == 0 { tokens + 10 } else { tokens })
    })
    .await;
    assert!(drift.drift && !drift.incomplete && drift.verdict().is_err());
    assert_eq!(drift.markdown.matches(" | drift |").count(), 1);
    assert_eq!(drift.markdown.matches(" | ok |").count(), 3);

    let unavailable = fixture(&ids, |tokens, i| match i {
        0 => ResponseTemplate::new(503).set_body_string(DUMMY),
        1 => ResponseTemplate::new(200).set_body_json(json!({"error":DUMMY})),
        2 => reference(0),
        _ => reference(tokens),
    })
    .await;
    assert!(unavailable.incomplete && !unavailable.drift && unavailable.verdict().is_err());
    assert_eq!(unavailable.markdown.matches("count unavailable").count(), 3);
    assert_eq!(unavailable.markdown.matches(" | ok |").count(), 1);

    let mixed = fixture(&[ids[0].clone(), "claude-unknown".into()], |tokens, _| {
        reference(tokens - 10)
    })
    .await;
    assert!(mixed.incomplete && mixed.drift && mixed.verdict().is_err());
    assert!(mixed.markdown.contains("offline estimator unavailable"));
}

proptest! {
    #[test]
    fn absolute_or_percentage_limit_is_inclusive(
        actual in 1u64..=u64::MAX, estimated in any::<u64>()
    ) {
        let difference = actual.abs_diff(estimated);
        let allowed = difference <= 2 || u128::from(difference) * 20 <= u128::from(actual);
        let limit = margin(actual);
        prop_assert_eq!(difference <= limit, allowed);
        prop_assert!(limit == 2 || u128::from(limit) * 20 <= u128::from(actual));
        prop_assert!(u128::from(limit + 1) * 20 > u128::from(actual));
    }
}
