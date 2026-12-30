//! The only path that may contact a provider (#298). No config discovery,
//! retries, arbitrary URLs, redirects or ambient proxy settings.

use std::{env, fs::File, io::Write, time::Duration};
use verona_provider::http::{BodyError, HttpClient, HttpConfig, ProxyConfig};
use verona_testkit::cassette::{Body, RecordedRequest};
use verona_types::time::{Clock, SystemClock};

use super::{
    Anthropic, Check, Failure, Gemini, Jev, OpenAi, PROVIDERS, Provider, RESPONSE_BYTES, Sample,
    Source, Subq, projection,
};

const TIMEOUT: Duration = Duration::from_secs(20);
const VALIDITY: u64 = 6 * 24 * 60 * 60;

pub(super) struct Grant {
    provider: Provider,
    deadline: u64,
    run: u64,
    key: String,
}

impl Grant {
    pub(super) fn read(get: impl Fn(&str) -> Option<String>) -> Check<Self> {
        let read = |name: &str| {
            get(name)
                .filter(|v| !v.trim().is_empty())
                .ok_or(Failure::Disabled)
        };
        if read("GITHUB_EVENT_NAME")? != "schedule"
            || read("GITHUB_RUN_ATTEMPT")? != "1"
            || read("VERONA_SMOKE_ENABLED")? != "true"
        {
            return Err(Failure::Disabled);
        }
        let name = read("VERONA_SMOKE_PROVIDER")?;
        let provider = PROVIDERS
            .into_iter()
            .find(|p| p.name() == name)
            .ok_or(Failure::Disabled)?;
        let number = |k: &str| {
            read(k)?
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or(Failure::Disabled)
        };
        Ok(Self {
            provider,
            deadline: number("VERONA_SMOKE_UNTIL")?,
            run: number("GITHUB_RUN_ID")?,
            key: read("VERONA_SMOKE_KEY")?,
        })
    }

    pub(super) fn check(&self, now: u64) -> Check {
        if !(TIMEOUT.as_secs() + 1..=VALIDITY).contains(&self.deadline.saturating_sub(now)) {
            return Err(Failure::Disabled);
        }
        Ok(())
    }

    fn origin(&self) -> &'static str {
        match self.provider {
            Anthropic => "https://api.anthropic.com",
            OpenAi => "https://api.openai.com",
            Gemini => "https://generativelanguage.googleapis.com",
            Subq => "https://api.subq.ai",
            Jev => "https://openrouter.ai",
        }
    }

    async fn send(
        &self,
        http: &HttpClient,
        origin: &str,
        request: &RecordedRequest,
    ) -> Check<Vec<u8>> {
        // The complete fixed suite has already matched the production adapters
        // in strict replay. Only the reviewed method/path and JSON are reused.
        let mut post = http
            .post(format!("{origin}{}", request.path))
            .body(request.body.as_bytes().to_vec());
        for (name, value) in self.provider.request_headers() {
            post = post.header(name, value);
        }
        post = match self.provider {
            Anthropic => post.header("x-api-key", &self.key),
            Gemini => post.header("x-goog-api-key", &self.key),
            _ => post.bearer_auth(&self.key),
        };
        let res = http.send(post).await.map_err(|e| {
            e.status()
                .map_or(Failure::Unavailable, |s| Failure::Http(s.as_u16()))
        })?;
        if res.status().as_u16() != 200 {
            return Err(Failure::Http(res.status().as_u16()));
        }
        let media = res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .ok_or(Failure::Contract)?;
        if !media
            .trim()
            .eq_ignore_ascii_case(self.provider.content_type())
        {
            return Err(Failure::Contract);
        }
        let body = res
            .bytes_limited(RESPONSE_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => Failure::Budget,
                BodyError::Read(_) => Failure::Unavailable,
            })?;
        Ok(body.into())
    }

    // The origin, clock and timeout can only be substituted by offline tests.
    #[expect(
        clippy::map_err_ignore,
        reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
    )]
    pub(super) async fn probe(
        &self,
        origin: &str,
        now: impl Fn() -> u64,
        timeout: Duration,
    ) -> Check<Vec<u8>> {
        let start = now();
        self.check(start)?;
        let mut sample = Sample::baseline(self.provider);
        sample.replay(self.provider).await?;
        let http = HttpClient::single_request(HttpConfig {
            proxy: ProxyConfig::Disabled,
            max_error_body_bytes: 0,
            ..HttpConfig::default()
        })
        .map_err(|_| Failure::Unavailable)?;
        sample.source = Source::Scheduled {
            run_id: self.run,
            unix_seconds: start,
        };
        for (case, item) in sample.cassette.interactions.iter_mut().enumerate() {
            self.check(now())?;
            let raw = tokio::time::timeout(timeout, self.send(&http, origin, &item.request))
                .await
                .map_err(|_| Failure::Timeout)??;
            // Check the actual bytes before discarding fields, including
            // duplicate answer keys that a JSON value would otherwise hide.
            item.response.chunks = vec![Body::from_bytes(&raw)];
            super::replay_one(self.provider, case, item).await?;
            item.response.chunks = projection::sanitize(self.provider, &raw)?;
        }
        sample.replay(self.provider).await?;
        let bytes = serde_json::to_string_pretty(&sample).map_err(|_| Failure::Artifact)?;
        if bytes.contains(&self.key) {
            return Err(Failure::Artifact);
        }
        Ok((bytes + "\n").into_bytes())
    }
}

#[tokio::test]
#[ignore = "opt-in scheduled checks with a time-limited provider budget"]
async fn live() -> Check {
    let grant = Grant::read(|k| env::var(k).ok())?;
    // The grant's deadline is a real time, so the live run reads the system
    // clock. A time before the epoch reads as 0, as before, which puts any
    // real deadline more than VALIDITY away, so the grant check fails.
    let clock: &dyn Clock = &SystemClock;
    let now = || u64::try_from(clock.now().as_unix_secs()).unwrap_or(0);
    let bytes = grant.probe(grant.origin(), now, TIMEOUT).await?;
    #[expect(
        clippy::map_err_ignore,
        reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
    )]
    File::create_new("provider-smoke.json")
        .and_then(|mut f| f.write_all(&bytes))
        .map_err(|_| Failure::Artifact)
}
