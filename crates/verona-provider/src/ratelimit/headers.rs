//! Provider quota header formats (#153).

use std::{num::NonZeroU32, time::Duration};

use governor::Quota;
use http::HeaderMap;
use verona_types::time::Timestamp;

pub(super) const DIMENSIONS: usize = 5;

#[derive(Clone, Copy)]
pub(super) enum Dimension {
    Requests,
    Tokens,
    Input,
    Output,
    Project,
}

impl Dimension {
    pub(super) const ALL: [Self; DIMENSIONS] = [
        Self::Requests,
        Self::Tokens,
        Self::Input,
        Self::Output,
        Self::Project,
    ];
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Requests => "requests",
            Self::Tokens => "tokens",
            Self::Input => "input-tokens",
            Self::Output => "output-tokens",
            Self::Project => "project-tokens",
        }
    }
    #[expect(
        clippy::expect_used,
        reason = "a rate of at most u32::MAX per minute gives a period of at least 14 ns, never zero"
    )]
    pub(super) fn quota(self, rate: NonZeroU32) -> Quota {
        // Round the period upward so integer nanoseconds never raise the rate.
        let period = Duration::from_nanos(60_000_000_000u64.div_ceil(u64::from(rate.get())));
        Quota::with_period(period)
            .expect("nonzero refill interval")
            .allow_burst(if matches!(self, Self::Requests) {
                NonZeroU32::MIN
            } else {
                rate
            })
    }
}

pub(super) struct Hint {
    pub(super) limit: Option<u32>,
    pub(super) remaining: Option<u64>,
    pub(super) reset: Option<Duration>,
}

/// The quota `headers` report for `dimension`. A reset given as a time is
/// measured from `now`; one not after `now` is no wait.
pub(super) fn hint(dimension: Dimension, headers: &HeaderMap, now: Timestamp) -> Option<Hint> {
    let name = dimension.name();
    let field = |suffix: &str| {
        let anth = format!("anthropic-ratelimit-{name}-{suffix}");
        let openai = format!("x-ratelimit-{suffix}-{name}");
        headers
            .get(anth)
            .or_else(|| headers.get(openai))
            .and_then(|v| v.to_str().ok())
    };
    let limit = field("limit").and_then(|s| s.parse().ok());
    let remaining = field("remaining").and_then(|s| s.parse().ok());
    let reset = field("reset").and_then(|s| {
        s.parse::<jiff::Timestamp>()
            .map(|t| Timestamp::from_millis(t.as_millisecond()).saturating_duration_since(now))
            .ok()
            .or_else(|| {
                jiff::fmt::friendly::SpanParser::new()
                    .parse_unsigned_duration(s)
                    .ok()
            })
    });
    (limit.is_some() || remaining.is_some()).then_some(Hint {
        limit,
        remaining,
        reset,
    })
}
