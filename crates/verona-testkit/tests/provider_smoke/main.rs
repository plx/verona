//! Offline contract replay and the isolated, scheduled provider probes (#298).
//! Ordinary CI only reads cassettes. No live credentials go to replay servers.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the scheduled live probe reads its grant from the environment"
)]

mod native;
mod projection;
mod schedule;
mod tests;

use serde::{Deserialize, Serialize};
use verona_testkit::cassette::{
    CASSETTE_VERSION, Cassette, CassetteConfig, Interaction, ReplayServer,
};

const CALLS: usize = 2;
const OUTPUT: u32 = 128;
const INPUT: u64 = 512;
const REQUEST_BYTES: usize = 1024;
const RESPONSE_BYTES: usize = 128 * 1024;
const CONTRACT: &str = "verona.provider-smoke.v1";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Provider {
    Anthropic,
    OpenAi,
    Gemini,
    Subq,
    Jev,
}

use Provider::{Anthropic, Gemini, Jev, OpenAi, Subq};

const PROVIDERS: [Provider; 5] = [Anthropic, OpenAi, Gemini, Subq, Jev];

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Anthropic => "anthropic",
            OpenAi => "openai",
            Gemini => "gemini",
            Subq => "subq",
            Jev => "jev",
        }
    }

    fn model(self) -> &'static str {
        match self {
            Anthropic => "claude-haiku-5-5",
            OpenAi => "gpt-5.4-nano-2026-03-17",
            Gemini => "gemini-3.5-flash-lite",
            Subq => verona_decision::subq::MODEL,
            Jev => verona_decision::jev::MODEL,
        }
    }

    fn request_headers(self) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if self == Anthropic {
            headers.push((
                "anthropic-version".into(),
                verona_provider_anthropic::wire::API_VERSION.into(),
            ));
        }
        headers.push(("content-type".into(), "application/json".into()));
        let accept = match self {
            Gemini | OpenAi => "text/event-stream",
            Anthropic | Subq | Jev => "*/*",
        };
        headers.push(("accept".into(), accept.into()));
        headers
    }

    fn content_type(self) -> &'static str {
        match self {
            Subq | Jev => "application/json",
            _ => "text/event-stream",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    Contract,
    Adapter,
    Budget,
    Disabled,
    Unavailable,
    Http(u16),
    Timeout,
    Artifact,
}

type Check<T = ()> = Result<T, Failure>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    contract: String,
    provider: Provider,
    requested_model: String,
    source: Source,
    cassette: Cassette,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    Synthetic,
    Scheduled { run_id: u64, unix_seconds: u64 },
}

impl Sample {
    fn baseline(provider: Provider) -> Self {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "tests/provider_smoke/fixtures/{}.json",
            provider.name()
        ));
        serde_json::from_slice(&std::fs::read(path).expect("read fixture")).expect("load fixture")
    }

    async fn replay(&self, provider: Provider) -> Check {
        if self.contract != CONTRACT
            || self.provider != provider
            || self.requested_model != provider.model()
            || self.cassette.version != CASSETTE_VERSION
            || self.cassette.interactions.len() != CALLS
        {
            return Err(Failure::Contract);
        }
        for (case, item) in self.cassette.interactions.iter().enumerate() {
            if item.request.body.as_bytes().len() > REQUEST_BYTES
                || item.response.body().len() > RESPONSE_BYTES
            {
                return Err(Failure::Budget);
            }
            if item.request.headers != provider.request_headers()
                || !item.request.path.starts_with('/')
                || item.response.status != 200
                || item.response.error.is_some()
                || item.response.headers
                    != [("content-type".into(), provider.content_type().into())]
            {
                return Err(Failure::Contract);
            }
            replay_one(provider, case, item).await?;
            projection::sanitize(provider, &item.response.body())?;
        }
        Ok(())
    }
}

#[expect(
    clippy::map_err_ignore,
    reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
)]
async fn replay_one(provider: Provider, case: usize, item: &Interaction) -> Check {
    let mut cassette = Cassette::new();
    cassette.interactions.push(item.clone());
    let server = ReplayServer::start(cassette, &CassetteConfig::default())
        .await
        .map_err(|_| Failure::Adapter)?;
    let port = server
        .uri()
        .strip_prefix("http://127.0.0.1:")
        .and_then(|s| s.parse().ok())
        .ok_or(Failure::Adapter)?;
    native::exchange(provider, port, case).await?;
    server.finish().map_err(|_| Failure::Contract)
}

#[tokio::test]
async fn replay_checked_in_contracts() {
    for provider in PROVIDERS {
        assert_eq!(
            Sample::baseline(provider).replay(provider).await,
            Ok(()),
            "{provider:?}"
        );
    }
}
