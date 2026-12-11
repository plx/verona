//! Quota accounting and concurrent, bounded admission (#153).

use super::*;
use crate::adapter::Secret;
use futures::future::{join_all, poll_immediate};
use http::HeaderValue;
use proptest::prelude::*;

fn key(provider: &str, secret: Option<&str>) -> RateLimitKey {
    RateLimitKey::new(
        provider,
        &reqwest::Url::parse("http://localhost/v1").unwrap(),
        &secret.map_or(Credentials::None, |value| {
            Credentials::ApiKey(Secret::new(value))
        }),
    )
}

const EMPTY: TokenBudget = TokenBudget {
    input: 0,
    output: 0,
};
fn token_count(tokens: u64) -> TokenBudget {
    TokenBudget {
        input: tokens,
        output: 0,
    }
}
fn headers(fields: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for &(key, value) in fields {
        out.insert(key, HeaderValue::from_static(value));
    }
    out
}

#[tokio::test(start_paused = true)]
async fn concurrent_sessions_reserve_both_dimensions_together() {
    let registry = RateLimits::new(
        Limits {
            requests: NonZeroU32::new(60),
            tokens: NonZeroU32::new(60),
        },
        Duration::from_secs(61),
    );
    let start = Instant::now();
    let mut granted = join_all((0..4).map(|_| async {
        let _reservation = registry
            .acquire(key("provider", None), token_count(30))
            .await
            .unwrap();
        start.elapsed().as_secs()
    }))
    .await;
    granted.sort_unstable();
    assert_eq!(granted, [0, 1, 30, 60]);
}

#[tokio::test(start_paused = true)]
async fn a_blocked_key_cannot_block_another_provider_or_credential() {
    let registry = RateLimits::new(
        Limits {
            requests: NonZeroU32::new(1),
            tokens: None,
        },
        Duration::from_secs(2),
    );
    drop(
        registry
            .acquire(key("a", Some("one")), EMPTY)
            .await
            .unwrap(),
    );
    let blocked = registry.acquire(key("a", Some("one")), EMPTY);
    let before = Instant::now();
    let (limited, other) = tokio::join!(blocked, async {
        drop(
            registry
                .acquire(key("a", Some("two")), EMPTY)
                .await
                .unwrap(),
        );
        drop(
            registry
                .acquire(key("b", Some("one")), EMPTY)
                .await
                .unwrap(),
        );
        before.elapsed()
    });
    assert!(matches!(limited,Err(RateLimitError::WaitExpired(d)) if d==Duration::from_secs(2)));
    assert_eq!(other, Duration::ZERO);
    assert_eq!(before.elapsed(), Duration::from_secs(2));
    assert!(!format!("{:?}", key("a", Some("secret-value"))).contains("secret-value"));
}

#[tokio::test(start_paused = true)]
async fn cancelled_waiters_and_oversized_requests_do_not_consume_capacity() {
    let registry = RateLimits::new(
        Limits {
            requests: NonZeroU32::new(60),
            tokens: NonZeroU32::new(60),
        },
        Duration::from_secs(3),
    );
    let k = key("a", None);
    assert!(matches!(
        registry.acquire(k.clone(), token_count(61)).await,
        Err(RateLimitError::ExceedsCapacity { capacity: 60, .. })
    ));
    drop(registry.acquire(k.clone(), token_count(60)).await.unwrap());
    let mut waiting = Box::pin(registry.acquire(k.clone(), token_count(60)));
    assert!(poll_immediate(&mut waiting).await.is_none());
    let mut next = Box::pin(registry.acquire(k, token_count(1)));
    assert!(poll_immediate(&mut next).await.is_none());
    drop(waiting);
    let start = Instant::now();
    drop(next.await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn response_headers_install_persistent_rates_and_conservative_remaining_counts() {
    let registry = RateLimits::new(Limits::default(), Duration::from_secs(61));
    let k = key("a", None);
    let first = registry.acquire(k.clone(), token_count(5)).await.unwrap();
    let later = registry.acquire(k.clone(), token_count(3)).await.unwrap();
    // The newer call finished without headers before the first reply arrived.
    drop(later);
    first.observe(
        StatusCode::OK,
        &headers(&[
            ("x-ratelimit-limit-tokens", "60"),
            ("x-ratelimit-remaining-tokens", "3"),
            ("x-ratelimit-reset-tokens", "4s"),
        ]),
    );
    let start = Instant::now();
    drop(registry.acquire(k.clone(), token_count(1)).await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(4));
    assert!(matches!(
        registry.acquire(k, token_count(61)).await,
        Err(RateLimitError::ExceedsCapacity { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn stale_headers_do_not_reopen_a_newer_exhausted_budget() {
    let registry = RateLimits::new(Limits::default(), Duration::from_secs(1));
    let k = key("a", None);
    let old = registry.acquire(k.clone(), EMPTY).await.unwrap();
    let new = registry.acquire(k.clone(), EMPTY).await.unwrap();
    new.observe(
        StatusCode::OK,
        &headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "2m0s"),
        ]),
    );
    old.observe(
        StatusCode::OK,
        &headers(&[("x-ratelimit-remaining-requests", "200")]),
    );
    assert!(matches!(
        registry.acquire(k, EMPTY).await,
        Err(RateLimitError::WaitExpired(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn anthropic_input_and_output_are_separate_and_retry_after_is_shared() {
    let registry = RateLimits::new(Limits::default(), Duration::from_secs(10));
    let k = key("anthropic", None);
    let observed = registry.acquire(k.clone(), EMPTY).await.unwrap();
    observed.observe(
        StatusCode::TOO_MANY_REQUESTS,
        &headers(&[
            ("retry-after", "3"),
            ("anthropic-ratelimit-input-tokens-limit", "90"),
            ("anthropic-ratelimit-output-tokens-limit", "10"),
        ]),
    );
    assert!(matches!(
        registry
            .acquire(
                k.clone(),
                TokenBudget {
                    input: 1,
                    output: 11
                }
            )
            .await,
        Err(RateLimitError::ExceedsCapacity {
            dimension: "output-tokens",
            ..
        })
    ));
    let start = Instant::now();
    drop(
        registry
            .acquire(
                k,
                TokenBudget {
                    input: 89,
                    output: 10,
                },
            )
            .await
            .unwrap(),
    );
    assert_eq!(start.elapsed(), Duration::from_secs(3));
    let absolute = headers::hint(
        Dimension::Requests,
        &headers(&[
            ("anthropic-ratelimit-requests-remaining", "0"),
            ("anthropic-ratelimit-requests-reset", "2025-01-01T00:00:03Z"),
        ]),
        humantime::parse_rfc3339("2025-01-01T00:00:00Z").unwrap(),
    )
    .unwrap();
    assert_eq!(absolute.reset, Some(Duration::from_secs(3)));
}

proptest! {
    #[test]
    fn weighted_reservations_never_exceed_initial_capacity_plus_refills(
        limit in 1_u32..500, steps in prop::collection::vec((0_u16..4000, 0_u16..600),1..50),
    ) {
        let mut now=Instant::now();
        let start=now;
        let mut bucket=Bucket::new(Dimension::Tokens,NonZeroU32::new(limit),now);
        let mut consumed=0_u128;
        for (millis, cost) in steps {
            now += Duration::from_millis(u64::from(millis));
            if bucket.wait(cost.into(),now) == Ok(Duration::ZERO) {
                bucket.reserve(cost.into());
                consumed+=u128::from(cost);
            }
            let generated = now.duration_since(start).as_nanos() * u128::from(limit) / 60_000_000_000;
            prop_assert!(consumed <= u128::from(limit) + generated);
        }
    }
}
