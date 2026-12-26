//! The polls of a device sign-in, what is left of one that fails (#1496), and
//! the pause after each (#1514), which ends with the code (#1543).
//!
//! `oauth2` repeats a poll that fails and drops the failure. RFC 8628, section
//! 3.5, asks a client to go on like that after a timeout. So the failure is
//! seen here, where the request is made.
//!
//! After a failure `oauth2` also cuts a pause of more than 10 seconds to 10.
//! Its `set_max_backoff_interval` takes one limit before the first poll, so it
//! cannot follow a pause that `slow_down` answers raise. So the pause is
//! corrected here, just before the sleep.

use std::{
    cell::{Cell, RefCell},
    sync::OnceLock,
    time::Duration,
};

use oauth2::{
    HttpRequest, HttpResponse, StandardDeviceAuthorizationResponse, SyncHttpClient,
    basic::BasicTokenResponse,
};
use verona_types::time::{Clock, Timestamp};

use super::{OAuthError, PublicClient, TransportFailure, device_error, system_time};

/// Polls the token endpoint for the grant of a device code until the code
/// expires. `waiting` gets each failure that differs from that of the poll
/// before.
pub(super) fn poll(
    client: &PublicClient,
    code: &StandardDeviceAuthorizationResponse,
    terms: &Terms,
    http: &impl SyncHttpClient<Error = OAuthError>,
    clock: &dyn Clock,
    waiting: impl FnMut(&OAuthError),
    sleep: impl Fn(Duration),
) -> Result<BasicTokenResponse, OAuthError> {
    let polls = Polls::new(http, waiting);
    let pace = Pace::new(terms.interval);
    // `oauth2` counts the lifetime from the first time that it reads. The last
    // pause ends by the same count.
    let start = OnceLock::<Timestamp>::new();
    // Set before a pause that ends with the code, and read as the time after
    // it. The clock can fall behind the sleep or be set back, and a poll would
    // then follow a pause that is shorter than the service asked for.
    let ended = OnceLock::<Timestamp>::new();
    client
        .exchange_device_access_token(code)
        .set_time_fn(|| {
            let now = ended.get().copied().unwrap_or_else(|| clock.now());
            start.get_or_init(|| now);
            system_time(now).into()
        })
        .request(
            &polls,
            |chosen| {
                let pause = pace.next(chosen, polls.timed_out());
                let now = clock.now();
                let expired = start
                    .get_or_init(|| now)
                    .saturating_add(terms.lifetime + PAST_THE_END);
                let left = expired.saturating_duration_since(now);
                if left <= pause {
                    ended.get_or_init(|| expired);
                }
                sleep(pause.min(left));
            },
            Some(terms.lifetime),
        )
        .map_err(|error| polls.into_failure().unwrap_or_else(|| device_error(error)))
}

/// `oauth2` still polls at the very end of the lifetime. A [`Timestamp`]
/// counts milliseconds, so the next one is the first without a poll.
const PAST_THE_END: Duration = Duration::from_millis(1);

/// The longest time that Verona accepts from a service: 136 years. The sums of
/// `oauth2` and of the clock stay far from their limits with it.
const LONGEST: Duration = Duration::from_secs(u32::MAX as u64);

/// How long a device code lives and how often the service lets a client poll.
#[derive(Debug)]
pub(super) struct Terms {
    lifetime: Duration,
    interval: Duration,
}

impl Terms {
    /// Reads the times of the service's answer. A lifetime over [`LONGEST`] is
    /// cut to it.
    ///
    /// # Errors
    /// Refuses an interval over [`LONGEST`]. `oauth2` takes the interval only
    /// from its own answer type, which cannot be changed, and panics when a
    /// `slow_down` answer raises one near `u64::MAX`.
    pub(super) fn new(code: &StandardDeviceAuthorizationResponse) -> Result<Self, OAuthError> {
        let interval = code.interval();
        if interval > LONGEST {
            return Err(OAuthError::Exchange);
        }
        Ok(Self {
            lifetime: code.expires_in().min(LONGEST),
            interval,
        })
    }
}

/// Sends the polls of one sign-in and keeps the failure of the last one.
struct Polls<'a, H, W> {
    http: &'a H,
    waiting: RefCell<W>,
    /// `None` once the token endpoint has answered.
    failure: RefCell<Option<OAuthError>>,
}

impl<'a, H, W> Polls<'a, H, W> {
    /// `waiting` gets each failure that differs from that of the poll before.
    fn new(http: &'a H, waiting: W) -> Self {
        Self {
            http,
            waiting: RefCell::new(waiting),
            failure: RefCell::new(None),
        }
    }

    /// Whether the last poll got no answer in time.
    fn timed_out(&self) -> bool {
        matches!(
            *self.failure.borrow(),
            Some(OAuthError::Transport(TransportFailure::TimedOut))
        )
    }

    /// Why the last poll got no usable answer.
    fn into_failure(self) -> Option<OAuthError> {
        self.failure.into_inner()
    }
}

impl<H, W> SyncHttpClient for Polls<'_, H, W>
where
    H: SyncHttpClient<Error = OAuthError>,
    W: FnMut(&OAuthError),
{
    type Error = OAuthError;

    fn call(&self, request: HttpRequest) -> Result<HttpResponse, OAuthError> {
        let failure = match self.http.call(request) {
            Ok(answer) => {
                self.failure.replace(None);
                return Ok(answer);
            }
            Err(failure) => failure,
        };
        if !can_pass(&failure) {
            self.failure.replace(Some(failure));
            // `oauth2` would go on after an error. An empty answer ends the
            // polls, and the sign-in then reports the failure.
            return Ok(HttpResponse::default());
        }
        let new = !self
            .failure
            .borrow()
            .as_ref()
            .is_some_and(|last| is_same(last, &failure));
        if new {
            (self.waiting.borrow_mut())(&failure);
        }
        self.failure.replace(Some(failure));
        // Only its presence counts: `oauth2` drops it and polls again.
        Err(OAuthError::Unavailable)
    }
}

/// The pause of a service that states none: RFC 8628, section 3.2.
const UNSTATED_INTERVAL: Duration = Duration::from_secs(5);

/// How much a timeout raises a pause that `oauth2` does not raise. It is what a
/// `slow_down` answer adds.
const TIMEOUT_RAISE: Duration = Duration::from_secs(5);

/// The pause between two polls of one sign-in. It never gets shorter.
struct Pace {
    pause: Cell<Duration>,
    /// The last pause that `oauth2` chose.
    chosen: Cell<Duration>,
}

impl Pace {
    /// `interval` is the pause that the service asks for. One of zero asks for
    /// no pause, and starts with that of an unstated one. `oauth2` still counts
    /// from zero, and twice zero is no raise, so a failure other than a timeout
    /// leaves the pause as it is.
    fn new(interval: Duration) -> Self {
        Self {
            pause: Cell::new(if interval.is_zero() {
                UNSTATED_INTERVAL
            } else {
                interval
            }),
            chosen: Cell::new(interval),
        }
    }

    /// The pause to make when `oauth2` chooses `chosen`. It takes over each
    /// raise, after a failure or a `slow_down` answer, and no cut.
    ///
    /// RFC 8628, section 3.5, says that a client MUST poll less often after
    /// each connection timeout. `oauth2` stops raising at 10 seconds, so a
    /// timeout then raises the pause here. The RFC only recommends to double
    /// it. The pause stays long for the rest of the sign-in, and doubling a
    /// long one would soon use up the lifetime of the code, so it grows by a
    /// fixed step. After any other failure it need not grow.
    fn next(&self, chosen: Duration, timed_out: bool) -> Duration {
        let mut raise = chosen.saturating_sub(self.chosen.replace(chosen));
        if timed_out && raise.is_zero() {
            raise = TIMEOUT_RAISE;
        }
        let pause = self.pause.get().saturating_add(raise);
        self.pause.set(pause);
        pause
    }
}

/// Whether the same request can succeed later. A wrong host name never does,
/// but the HTTP client reports it as it reports a network that is down.
fn can_pass(failure: &OAuthError) -> bool {
    match failure {
        OAuthError::Unavailable => true,
        OAuthError::Transport(failure) => match failure {
            TransportFailure::Refused
            | TransportFailure::Connect
            | TransportFailure::TimedOut
            | TransportFailure::Interrupted => true,
            TransportFailure::Build | TransportFailure::TooLarge | TransportFailure::Panicked => {
                false
            }
        },
        // `Http::call` returns no other error. If it did, or for a new
        // variant, the sign-in ends with that error instead of waiting.
        _ => false,
    }
}

fn is_same(last: &OAuthError, next: &OAuthError) -> bool {
    match (last, next) {
        (OAuthError::Transport(last), OAuthError::Transport(next)) => last == next,
        (OAuthError::Unavailable, OAuthError::Unavailable) => true,
        // Any other pair, also with a new variant, is a change to report.
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use verona_types::time::ManualClock;

    use super::{super::OAuthClient, *};

    fn code(lifetime: u64, interval: u64) -> StandardDeviceAuthorizationResponse {
        serde_json::from_value(json!({
            "device_code": "private-device",
            "user_code": "USER-123",
            "verification_uri": "https://issuer.example/verify",
            "expires_in": lifetime,
            "interval": interval
        }))
        .unwrap()
    }

    #[test]
    fn a_service_can_state_no_time_that_leaves_the_range() {
        let longest = LONGEST.as_secs();
        for (lifetime, kept) in [
            (0, 0),
            (900, 900),
            (longest + 1, longest),
            (u64::MAX, longest),
        ] {
            let terms = Terms::new(&code(lifetime, longest)).unwrap();
            assert_eq!(terms.lifetime, Duration::from_secs(kept));
            assert_eq!(terms.interval, LONGEST);
        }
        for interval in [longest + 1, u64::MAX - 5, u64::MAX] {
            let error = Terms::new(&code(900, interval)).unwrap_err();
            assert!(matches!(error, OAuthError::Exchange), "{error:?}");
        }
    }

    /// `oauth2` raises no pause of 10 seconds or more after a timeout, and none
    /// of zero (#1543).
    #[test]
    fn each_timeout_makes_the_polls_less_frequent() {
        use TransportFailure::{Refused, TimedOut};
        for (interval, results, pauses) in [
            (
                30,
                vec![
                    Some(TimedOut),
                    Some(TimedOut),
                    Some(Refused),
                    Some(TimedOut),
                ],
                [35, 40, 40, 45],
            ),
            // `oauth2` doubles these, up to 10 seconds.
            (3, vec![Some(TimedOut); 4], [6, 10, 15, 20]),
            (0, vec![Some(TimedOut); 4], [10, 15, 20, 25]),
            // Another failure is no reason to slow down.
            (30, vec![Some(Refused); 4], [30; 4]),
        ] {
            let mut results = results;
            // Ends the polls.
            results.push(None);
            let code = code(900, interval);
            let client = OAuthClient::new("app", "https://issuer.example/token").unwrap();
            let clock = ManualClock::new(Timestamp::from_unix_secs(1_000));
            let slept = RefCell::new(Vec::new());
            let result = poll(
                &client.base(),
                &code,
                &Terms::new(&code).unwrap(),
                &Script(RefCell::new(results.into_iter())),
                &clock,
                |_| {},
                |pause| {
                    clock.advance(pause);
                    slept.borrow_mut().push(pause.as_secs());
                },
            );
            assert!(matches!(result, Err(OAuthError::Exchange)));
            assert_eq!(slept.into_inner(), pauses, "{interval}");
        }
    }

    /// A pause that the end of the code cuts short is shorter than the service
    /// asked for. The sleep and the clock can disagree, and a poll after it
    /// would come too soon (#1543).
    #[test]
    fn no_poll_follows_the_last_pause_when_the_clock_falls_behind() {
        let code = code(40, 60);
        let client = OAuthClient::new("app", "https://issuer.example/token").unwrap();
        let clock = ManualClock::new(Timestamp::from_unix_secs(1_000));
        let slept = RefCell::new(Vec::new());
        let result = poll(
            &client.base(),
            &code,
            &Terms::new(&code).unwrap(),
            // A second poll finds no result and panics.
            &Script(RefCell::new(
                vec![Some(TransportFailure::Refused)].into_iter(),
            )),
            &clock,
            |_| {},
            |pause| {
                clock.advance(pause.saturating_sub(Duration::from_millis(2)));
                slept.borrow_mut().push(pause.as_secs());
            },
        );
        assert!(matches!(
            result,
            Err(OAuthError::Transport(TransportFailure::Refused))
        ));
        assert_eq!(slept.into_inner(), [40]);
    }

    /// Answers each poll with the next result.
    struct Script(RefCell<std::vec::IntoIter<Option<TransportFailure>>>);

    impl SyncHttpClient for Script {
        type Error = OAuthError;

        fn call(&self, _: HttpRequest) -> Result<HttpResponse, OAuthError> {
            match self.0.borrow_mut().next().unwrap() {
                Some(failure) => Err(failure.into()),
                None => Ok(HttpResponse::new(b"answer".to_vec())),
            }
        }
    }

    #[test]
    fn a_failure_is_told_when_it_starts_or_changes_and_a_final_one_ends_the_polls() {
        use TransportFailure::{Build, Connect, Refused};
        let results = vec![
            Some(Refused),
            Some(Refused),
            Some(Connect),
            None,
            Some(Connect),
            Some(Build),
        ];
        let http = Script(RefCell::new(results.into_iter()));
        let mut told = Vec::new();
        let polls = Polls::new(&http, |failure: &OAuthError| {
            told.push(format!("{failure:?}"));
        });
        let answers: Vec<_> = (0..6)
            .map(|_| polls.call(HttpRequest::default()).ok())
            .map(|answer| answer.map(HttpResponse::into_body))
            .collect();
        let answer = Some(b"answer".to_vec());
        assert_eq!(answers, [None, None, None, answer, None, Some(Vec::new())]);
        assert!(matches!(
            polls.into_failure(),
            Some(OAuthError::Transport(Build))
        ));
        assert_eq!(
            told,
            [
                "Transport(Refused)",
                "Transport(Connect)",
                "Transport(Connect)"
            ]
        );
    }
}
