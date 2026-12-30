//! Quota accounting and concurrent, bounded admission (#153).

use super::*;
use futures::future::{join_all, poll_immediate};
use http::HeaderValue;
use proptest::prelude::*;
use verona_types::secret::Secret;

#[test]
fn frozen_bytes_round_up_and_only_an_absent_reservation_uses_the_default() {
    for (body, input) in [
        ("", 0),
        ("a", 1),
        ("ab", 1),
        ("abc", 1),
        ("abcd", 2),
        ("日é", 2),
    ] {
        for (reservation, output) in [
            (None, 1024),
            (Some(0), 0),
            (Some(1), 1),
            (Some(u64::MAX), u64::MAX),
        ] {
            assert_eq!(
                TokenBudget::for_body(body.as_bytes(), reservation),
                TokenBudget { input, output },
                "{body:?}, {reservation:?}"
            );
        }
    }
}

#[test]
fn cap_precedence_includes_zero_and_falls_back_on_malformed_json() {
    use crate::adapter::{AdapterInfo, SourceMap};
    for (body, output) in [
        ("{}", 1024),
        ("{", 1024),
        (r#"{"max_tokens":null}"#, 1024),
        (r#"{"max_tokens":-1}"#, 1024),
        (r#"{"max_tokens":5,"max_output_tokens":"invalid"}"#, 1024),
        (r#"{"max_tokens":5}"#, 5),
        (r#"{"max_tokens":5,"max_completion_tokens":1}"#, 1),
        (
            r#"{"max_tokens":5,"max_completion_tokens":1,"max_output_tokens":0}"#,
            0,
        ),
        (r#"{"max_output_tokens":18446744073709551615}"#, u64::MAX),
    ] {
        let request = LoweredRequest::new(
            AdapterInfo::new("fixture", "test"),
            "model".into(),
            body,
            SourceMap::new(),
        );
        let budget = TokenBudget::for_request(&request);
        assert_eq!(budget.output, output, "{body}");
        assert_eq!(budget.input, u64::try_from(body.len()).unwrap().div_ceil(3));
        if output == u64::MAX {
            assert_eq!(budget.charges()[Dimension::Tokens], u64::MAX);
        }
    }
}

fn key(quota: impl Into<QuotaScope>, secret: Option<&str>) -> RateLimitKey {
    RateLimitKey::new(
        quota.into(),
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
/// The wall-clock time the responses in these tests arrive at.
const NOW: Timestamp = Timestamp::from_millis(1_735_689_600_000);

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
async fn a_blocked_key_cannot_block_another_scope_or_credential() {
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
    assert_eq!(
        format!("{:?}", key("a", Some("secret-value"))),
        r#"RateLimitKey { quota: "a", origin: "http://localhost", .. }"#
    );
}

#[test]
fn adapter_scopes_keep_the_existing_bucket_names() {
    use verona_types::{ANTHROPIC_ADAPTER, GOOGLE_ADAPTER, OPENAI_ADAPTER};

    for (adapter, bucket) in [
        (&*ANTHROPIC_ADAPTER, "anthropic"),
        (&*GOOGLE_ADAPTER, "google"),
        (&*OPENAI_ADAPTER, "openai"),
        (&AdapterId::new("Lab.dev"), "Lab.dev"),
        (
            &AdapterId::new("azure.resource.demo.chat"),
            "azure.resource.demo.chat",
        ),
    ] {
        assert_eq!(QuotaScope::for_adapter(adapter).as_str(), bucket);
    }
}

#[tokio::test(start_paused = true)]
async fn a_cooldown_is_local_to_the_scope_origin_and_credential() {
    let limits = RateLimits::new(Limits::default(), Duration::from_secs(6));
    for (scope, independent) in [
        ("anthropic", "anthropic/count_tokens"),
        ("vertex/project-a", "vertex/project-b"),
    ] {
        let origin = "https://api.example.org/v1/messages".parse().unwrap();
        let credentials = Credentials::ApiKey(Secret::new("one"));
        let scope = QuotaScope::new(scope);
        let k = RateLimitKey::new(scope.clone(), &origin, &credentials);
        limits.acquire(k, EMPTY).await.unwrap().observe(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "5")]),
            NOW,
        );
        let start = Instant::now();
        for other in [
            "http://api.example.org/v1/messages",
            "https://other.example.org/v1/messages",
            "https://api.example.org:8443/v1/messages",
        ] {
            let url = other.parse().unwrap();
            let k = RateLimitKey::new(scope.clone(), &url, &credentials);
            drop(limits.acquire(k, EMPTY).await.unwrap());
        }
        for other in [
            RateLimitKey::new(QuotaScope::new(independent), &origin, &credentials),
            RateLimitKey::new(scope.clone(), &origin, &Credentials::None),
            RateLimitKey::new(
                scope.clone(),
                &origin,
                &Credentials::ApiKey(Secret::new("two")),
            ),
        ] {
            drop(limits.acquire(other, EMPTY).await.unwrap());
        }
        assert_eq!(start.elapsed(), Duration::ZERO);

        // The credential bytes still identify the account across auth schemes.
        let path = "https://API.example.org:443/elsewhere".parse().unwrap();
        let bearer = Credentials::BearerToken(Secret::new("one"));
        let same = RateLimitKey::new(scope, &path, &bearer);
        drop(limits.acquire(same, EMPTY).await.unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(5));
    }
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
    registry.acquire(k.clone(), EMPTY).await.unwrap().observe(
        StatusCode::OK,
        &HeaderMap::new(),
        NOW,
    );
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
        NOW,
    );
    let start = Instant::now();
    drop(registry.acquire(k.clone(), token_count(1)).await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert!(matches!(
        registry.acquire(k, token_count(61)).await,
        Err(RateLimitError::ExceedsCapacity { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn exhausted_reported_tokens_replenish_before_full_reset() {
    let registry = RateLimits::new(Limits::default(), Duration::from_secs(30));
    let k = key("anthropic", None);
    registry.acquire(k.clone(), EMPTY).await.unwrap().observe(
        StatusCode::OK,
        &headers(&[
            ("anthropic-ratelimit-input-tokens-limit", "60000"),
            ("anthropic-ratelimit-input-tokens-remaining", "0"),
            ("anthropic-ratelimit-input-tokens-reset", "60s"),
        ]),
        NOW,
    );
    let start = Instant::now();
    drop(
        registry
            .acquire(k.clone(), token_count(1000))
            .await
            .unwrap(),
    );
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    drop(registry.acquire(k, token_count(2000)).await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(3));
}

#[tokio::test(start_paused = true)]
async fn stale_headers_do_not_reopen_a_newer_exhausted_budget() {
    let registry = RateLimits::new(Limits::default(), Duration::from_secs(1));
    let k = key("a", None);
    registry.acquire(k.clone(), EMPTY).await.unwrap().observe(
        StatusCode::OK,
        &HeaderMap::new(),
        NOW,
    );
    let old = registry.acquire(k.clone(), EMPTY).await.unwrap();
    let new = registry.acquire(k.clone(), EMPTY).await.unwrap();
    new.observe(
        StatusCode::OK,
        &headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "2m0s"),
        ]),
        NOW,
    );
    old.observe(
        StatusCode::OK,
        &headers(&[("x-ratelimit-remaining-requests", "200")]),
        NOW,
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
        NOW,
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
        NOW,
    )
    .unwrap();
    assert_eq!(absolute.reset, Some(Duration::from_secs(3)));
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_date_and_a_reset_time_are_measured_from_the_response_time() {
    let registry = RateLimits::new(Limits::default(), Duration::from_secs(30));
    let k = key("dated", None);
    // NOW is 2025-01-01T00:00:00Z, long before the system's clock.
    registry.acquire(k.clone(), EMPTY).await.unwrap().observe(
        StatusCode::TOO_MANY_REQUESTS,
        &headers(&[("retry-after", "Wed, 01 Jan 2025 00:00:05 GMT")]),
        NOW,
    );
    let start = Instant::now();
    let reservation = registry.acquire(k.clone(), EMPTY).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    reservation.observe(
        StatusCode::OK,
        &headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "2025-01-01T00:00:07Z"),
        ]),
        NOW.saturating_add(Duration::from_secs(5)),
    );
    drop(registry.acquire(k, EMPTY).await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(7));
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

#[tokio::test(start_paused = true)]
async fn a_cold_key_waits_for_quota_discovery_and_recovers_a_cancelled_probe() {
    let limits = RateLimits::new(Limits::default(), Duration::from_secs(5));
    let k = key("new", None);
    let probe = limits.acquire(k.clone(), EMPTY).await.unwrap();
    let mut next = Box::pin(limits.acquire(k.clone(), EMPTY));
    assert!(poll_immediate(&mut next).await.is_none());
    drop(probe);
    let next = next.await.unwrap();
    next.observe(
        StatusCode::OK,
        &headers(&[("x-ratelimit-limit-requests", "60")]),
        NOW,
    );
    let begin = Instant::now();
    drop(limits.acquire(k, EMPTY).await.unwrap());
    assert_eq!(begin.elapsed(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn smaller_calls_do_not_jump_a_waiting_large_reservation() {
    let limits = RateLimits::new(
        Limits {
            requests: None,
            tokens: NonZeroU32::new(60),
        },
        Duration::from_secs(65),
    );
    let k = key("fifo", None);
    drop(limits.acquire(k.clone(), token_count(60)).await.unwrap());
    let start = Instant::now();
    let mut large = Box::pin(limits.acquire(k.clone(), token_count(60)));
    assert!(poll_immediate(&mut large).await.is_none());
    let mut small = Box::pin(limits.acquire(k, token_count(1)));
    assert!(poll_immediate(&mut small).await.is_none());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(poll_immediate(&mut small).await.is_none());
    drop(large.await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(60));
    drop(small.await.unwrap());
    assert_eq!(start.elapsed(), Duration::from_secs(61));
}

#[tokio::test(start_paused = true)]
async fn idle_keys_expire_without_discarding_active_cooldowns() {
    let registry = RateLimits::new(Limits::default(), Duration::ZERO);
    registry
        .acquire(key("old", None), EMPTY)
        .await
        .unwrap()
        .observe(StatusCode::OK, &HeaderMap::new(), NOW);
    registry
        .acquire(key("held", None), EMPTY)
        .await
        .unwrap()
        .observe(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "7200")]),
            NOW,
        );
    tokio::time::advance(Duration::from_secs(3601)).await;
    drop(registry.acquire(key("new", None), EMPTY).await.unwrap());
    assert!(
        !registry
            .entries
            .lock()
            .unwrap()
            .entries
            .contains_key(&key("old", None))
    );
    assert!(matches!(
        registry.acquire(key("held", None), EMPTY).await,
        Err(RateLimitError::WaitExpired(_))
    ));
}

#[test]
fn a_budget_charges_each_dimension_by_name() {
    let charges = TokenBudget {
        input: 3,
        output: 4,
    }
    .charges();
    assert_eq!(charges[Dimension::Requests], 1);
    assert_eq!(charges[Dimension::Tokens], 7);
    assert_eq!(charges[Dimension::Input], 3);
    assert_eq!(charges[Dimension::Output], 4);
    assert_eq!(charges[Dimension::Project], 7);
    let values: Vec<u64> = charges.values().copied().collect();
    assert_eq!(values, [1, 7, 3, 4, 7], "values follow Dimension::ALL");
}
