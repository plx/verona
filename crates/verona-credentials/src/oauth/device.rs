//! The polls of a device sign-in, and what is left of one that fails (#1496).
//!
//! `oauth2` repeats a poll that fails and drops the failure. RFC 8628, section
//! 3.5, asks a client to go on like that after a timeout. So the failure is
//! seen here, where the request is made.

use std::cell::RefCell;

use oauth2::{HttpRequest, HttpResponse, SyncHttpClient};

use super::{OAuthError, TransportFailure};

/// Sends the polls of one sign-in and keeps the failure of the last one.
pub(super) struct Polls<'a, H, W> {
    http: &'a H,
    waiting: RefCell<W>,
    /// `None` once the token endpoint has answered.
    failure: RefCell<Option<OAuthError>>,
}

impl<'a, H, W> Polls<'a, H, W> {
    /// `waiting` gets each failure that differs from that of the poll before.
    pub(super) fn new(http: &'a H, waiting: W) -> Self {
        Self {
            http,
            waiting: RefCell::new(waiting),
            failure: RefCell::new(None),
        }
    }

    /// Why the last poll got no usable answer.
    pub(super) fn into_failure(self) -> Option<OAuthError> {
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
    use super::*;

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
