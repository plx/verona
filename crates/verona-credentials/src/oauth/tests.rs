//! Private mock authorization server and synthetic native vault tests (#199).

use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use oauth2::{PkceCodeChallenge, PkceCodeVerifier};
use serde_json::json;
use tempfile::TempDir;
use verona_config::paths::StorageLayout;
use verona_types::{error::ErrorChain, time::ManualClock};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path},
};

use super::*;
use crate::resolve::{CredentialError, CredentialResolver, CredentialsConfig, KeySource};

fn fixture(name: &str) -> (TempDir, CredentialStore, OAuthAccount) {
    let dir = TempDir::new().unwrap();
    let store = CredentialStore::simulated(&StorageLayout::under_home(dir.path()));
    let account = OAuthAccount::new(&store, name.parse().unwrap());
    (dir, store, account)
}

/// A clock that reads `secs` whole seconds after the Unix epoch.
fn at(secs: i64) -> Arc<ManualClock> {
    Arc::new(ManualClock::new(Timestamp::from_unix_secs(secs)))
}

fn fields(bytes: &[u8]) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(bytes).into_owned().collect()
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client plays the browser, on a thread that the test joins"
)]
async fn browser_pkce_state_callback_and_bearer_resolve_through_a_mock_issuer() {
    let server = MockServer::start().await;
    let challenge = Arc::new(Mutex::new(String::new()));
    let issued = Arc::clone(&challenge);
    Mock::given(method("GET"))
        .and(path("/authorize"))
        .respond_with(move |r: &Request| {
            let args = fields(r.url.query().unwrap().as_bytes());
            assert_eq!(args["client_id"], "public-app");
            assert_eq!(args["scope"], "profile");
            assert_eq!(args["response_type"], "code");
            assert_eq!(args["code_challenge_method"], "S256");
            *issued.lock().unwrap() = args["code_challenge"].clone();
            let mut to = Url::parse(&args["redirect_uri"]).unwrap();
            assert_eq!(to.host_str(), Some("127.0.0.1"));
            assert_eq!(to.path(), "/oauth/callback");
            to.query_pairs_mut()
                .append_pair("code", "synthetic-code")
                .append_pair("state", &args["state"]);
            ResponseTemplate::new(302).insert_header("location", to.as_str())
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(header("user-agent", verona_provider::http::USER_AGENT))
        .respond_with(move |r: &Request| {
            let args = fields(&r.body);
            assert_eq!(args["grant_type"], "authorization_code");
            assert_eq!(args["client_id"], "public-app");
            assert_eq!(args["code"], "synthetic-code");
            assert!(!args.contains_key("client_secret"));
            let verifier = PkceCodeVerifier::new(args["code_verifier"].clone());
            let calculated = PkceCodeChallenge::from_code_verifier_sha256(&verifier);
            assert_eq!(calculated.as_str(), &*challenge.lock().unwrap());
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "synthetic-access",
                "refresh_token": "synthetic-refresh",
                "token_type": "Bearer",
                "expires_in": 3600
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let (_home, store, account) = fixture("service");
    let base = server.uri();
    let account_for_login = account.clone();
    tokio::task::spawn_blocking(move || {
        let client = OAuthClient::new("public-app", &format!("{base}/token"))
            .unwrap()
            .with_scope("profile");
        let mut browser = None;
        client
            .sign_in_browser(&account_for_login, &format!("{base}/authorize"), |url| {
                let url = url.clone();
                browser = Some(thread::spawn(move || {
                    let args = fields(url.query().unwrap().as_bytes());
                    let mut wrong = Url::parse(&args["redirect_uri"]).unwrap();
                    wrong
                        .query_pairs_mut()
                        .append_pair("state", "unrelated-state")
                        .append_pair("code", "not-redeemed");
                    let web = reqwest::blocking::Client::builder()
                        .timeout(Duration::from_secs(5))
                        .build()
                        .unwrap();
                    assert_eq!(web.get(wrong).send().unwrap().status(), 400);
                    assert_eq!(web.get(url).send().unwrap().status(), 200);
                }));
                Ok(())
            })
            .unwrap();
        browser.unwrap().join().unwrap();
    })
    .await
    .unwrap();
    let resolver =
        CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new(), None)
            .with_store(store.clone());
    let credential = resolver.resolve(&"service".into()).unwrap();
    assert_eq!(credential.key.expose_secret(), "synthetic-access");
    assert_eq!(credential.source, KeySource::OAuth(account.clone()));
    assert_eq!(
        OAuthAccount::names(&store).unwrap(),
        ["service".parse().unwrap()]
    );
    assert_eq!(store.list().unwrap(), Vec::<CredentialName>::new());
    assert!(!format!("{account:?} {credential:?}").contains("synthetic-"));
    assert!(account.remove().unwrap());
    assert!(resolver.resolve(&"service".into()).is_err());
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test checks that device polling really waited"
)]
async fn device_code_prompts_without_disclosing_the_device_secret_and_observes_polling() {
    let server = MockServer::start().await;
    let verify = format!("{}/verify", server.uri());
    let expected = verify.clone();
    Mock::given(method("POST"))
        .and(path("/device"))
        .respond_with(move |r: &Request| {
            let args = fields(&r.body);
            assert_eq!(args["client_id"], "public-app");
            ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "synthetic-device",
                "user_code": "USER-123",
                "verification_uri": expected,
                "expires_in": 60,
                "interval": 1
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let polls = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(move |r: &Request| {
            let args = fields(&r.body);
            assert_eq!(args["device_code"], "synthetic-device");
            assert_eq!(
                args["grant_type"],
                "urn:ietf:params:oauth:grant-type:device_code"
            );
            if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(400).set_body_json(json!({"error":"authorization_pending"}))
            } else {
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token":"device-access","token_type":"bearer"}))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let (_home, _, account) = fixture("device-account");
    let base = server.uri();
    tokio::task::spawn_blocking(move || {
        let client = OAuthClient::new("public-app", &format!("{base}/token")).unwrap();
        let start = std::time::Instant::now();
        client
            .sign_in_device(
                &account,
                &format!("{base}/device"),
                |url, code| {
                    assert_eq!(url.as_str(), verify);
                    assert_eq!(code, "USER-123");
                    Ok(())
                },
                |failure| panic!("{failure:?}"),
            )
            .unwrap();
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert_eq!(
            account.access_token().unwrap().unwrap().expose_secret(),
            "device-access"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn refresh_is_single_flight_per_account_and_honors_refresh_token_rotation() {
    let server = MockServer::start().await;
    let calls = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(move |r: &Request| {
            let args = fields(&r.body);
            assert_eq!(args["grant_type"], "refresh_token");
            assert_eq!(args["client_id"], "app");
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                assert_eq!(args["refresh_token"], "original-refresh");
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(60))
                    .set_body_json(json!({
                        "access_token": "first-access",
                        "refresh_token": "rotated-refresh",
                        "token_type": "Bearer",
                        "expires_in": 100,
                    }))
            } else {
                assert_eq!(args["refresh_token"], "rotated-refresh");
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "next-access",
                    "token_type": "bearer",
                    "expires_in": 100,
                }))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let (_home, store, account) = fixture("account");
    account
        .save(&Record {
            client_id: "app".into(),
            resource: None,
            scopes: Vec::new(),
            token_url: format!("{}/token", server.uri()),
            access_token: "original-access".into(),
            refresh_token: Some("original-refresh".into()),
            expires_at: Some(100),
            refresh_at: Some(90),
        })
        .unwrap();
    tokio::task::spawn_blocking(move || {
        let clock = at(89);
        let account = account.with_clock(Arc::<ManualClock>::clone(&clock));
        assert_eq!(
            account.access_token().unwrap().unwrap().expose_secret(),
            "original-access"
        );
        clock.set(Timestamp::from_unix_secs(90));
        thread::scope(|scope| {
            for _ in 0..12 {
                let independent = OAuthAccount::new(&store, "account".parse().unwrap())
                    .with_clock(Arc::<ManualClock>::clone(&clock));
                scope.spawn(move || {
                    assert_eq!(
                        independent.access_token().unwrap().unwrap().expose_secret(),
                        "first-access"
                    );
                });
            }
        });
        clock.set(Timestamp::from_unix_secs(181));
        assert_eq!(
            account.access_token().unwrap().unwrap().expose_secret(),
            "next-access"
        );
        assert_eq!(
            account
                .read()
                .unwrap()
                .unwrap()
                .refresh_token
                .as_ref()
                .map(ExposeSecret::expose_secret),
            Some("rotated-refresh")
        );
    })
    .await
    .unwrap();
}

#[test]
fn endpoints_reject_plaintext_credentials_in_urls_and_fragments() {
    for url in [
        "http://example.com/token",
        "http://127.0.0.1.example.com/token",
        "https://admin:pass@example.com/token",
        "https://example.com/token#fragment",
        "file:///tmp/token",
    ] {
        assert!(OAuthClient::new("app", url).is_err());
    }
    for url in [
        "http://127.0.0.1:9080/token",
        "http://127.0.0.2/token",
        "http://LOCALHOST/token?tenant=1",
        "http://[::1]/token",
        "https://issuer.example/token",
    ] {
        assert!(OAuthClient::new("app", url).is_ok());
    }
}

#[tokio::test]
async fn transient_refresh_errors_preserve_the_grant_for_a_successful_retry() {
    let server = MockServer::start().await;
    let attempts = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(move |request: &Request| {
            assert_eq!(fields(&request.body)["refresh_token"], "original");
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => ResponseTemplate::new(503).set_body_string("private server details"),
                1 => ResponseTemplate::new(429),
                2 => ResponseTemplate::new(400)
                    .set_body_json(json!({"error": "temporarily_unavailable"})),
                _ => ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "recovered", "token_type": "bearer"})),
            }
        })
        .expect(4)
        .mount(&server)
        .await;
    let (_home, _, account) = fixture("recoverable");
    account
        .save(&Record {
            client_id: "public".into(),
            resource: None,
            scopes: Vec::new(),
            token_url: format!("{}/token", server.uri()),
            access_token: "previous".into(),
            refresh_token: Some("original".into()),
            expires_at: Some(20),
            refresh_at: Some(18),
        })
        .unwrap();
    tokio::task::spawn_blocking(move || {
        let account = account.with_clock(at(20));
        for _ in 0..3 {
            assert!(matches!(
                account.access_token(),
                Err(OAuthError::Unavailable)
            ));
        }
        assert_eq!(
            account.access_token().unwrap().unwrap().expose_secret(),
            "recovered"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejected_refresh_preserves_grant_and_omits_server_text_from_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"error":"invalid_grant","error_description":"private-server-detail"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let (_home, _, account) = fixture("rejected");
    account
        .save(&Record {
            client_id: "app".into(),
            resource: None,
            scopes: Vec::new(),
            token_url: format!("{}/token", server.uri()),
            access_token: "previous-access".into(),
            refresh_token: Some("old-refresh".into()),
            expires_at: Some(20),
            refresh_at: Some(18),
        })
        .unwrap();
    tokio::task::spawn_blocking(move || {
        let account = account.with_clock(at(20));
        let err = account.access_token().unwrap_err();
        assert!(matches!(err, OAuthError::Refresh));
        let text = format!("{err} {err:?}");
        for private in ["private-server-detail", "previous-access", "old-refresh"] {
            assert!(!text.contains(private));
        }
        let old = account.read().unwrap().unwrap();
        assert_eq!(old.access_token.expose_secret(), "previous-access");
        assert_eq!(
            old.refresh_token.as_ref().map(ExposeSecret::expose_secret),
            Some("old-refresh")
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client plays the browser, on a thread that the test joins"
)]
async fn a_state_bound_denial_does_not_exchange_or_store_a_bearer_token() {
    let issuer = MockServer::start().await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&issuer)
        .await;
    let (_home, _, account) = fixture("denied");
    let base = issuer.uri();
    tokio::task::spawn_blocking(move || {
        let client = OAuthClient::new("app", &format!("{base}/token")).unwrap();
        let mut callback = None;
        let result = client.sign_in_browser(&account, &format!("{base}/authorize"), |url| {
            let args = fields(url.query().unwrap().as_bytes());
            let mut redirect = Url::parse(&args["redirect_uri"]).unwrap();
            redirect
                .query_pairs_mut()
                .append_pair("state", &args["state"])
                .append_pair("error", "access_denied");
            callback = Some(thread::spawn(move || {
                reqwest::blocking::get(redirect).unwrap().status()
            }));
            Ok(())
        });
        assert!(matches!(result, Err(OAuthError::Denied)));
        assert_eq!(callback.unwrap().join().unwrap(), 200);
        assert!(account.access_token().unwrap().is_none());
    })
    .await
    .unwrap();
}

/// A loopback port on which nothing listens.
fn closed_port() -> String {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", free.local_addr().unwrap())
}

/// The error of a sign-in, a sign-in that stored no grant.
fn refused(account: &OAuthAccount, result: Result<(), OAuthError>) -> String {
    let error = result.unwrap_err();
    let debug = format!("{error:?}");
    assert!(!debug.contains("private"), "{debug}");
    assert!(account.access_token().unwrap().is_none());
    ErrorChain::new(&error).to_string()
}

/// These were all "the OAuth token exchange failed" (#791).
#[tokio::test]
async fn a_device_sign_in_that_fails_says_why_without_the_servers_text() {
    let answers = [
        (
            json!({"error": "access_denied", "error_description": "private"}),
            "OAuth authorization was declined",
        ),
        (
            json!({"error": "expired_token", "error_description": "private"}),
            "OAuth sign-in timed out",
        ),
        (
            json!({"error": "private", "error_description": "private"}),
            "the OAuth token exchange failed",
        ),
        (
            json!({"access_token": ["private"]}),
            "the OAuth token exchange failed",
        ),
    ];
    for (answer, reason) in answers {
        let server = MockServer::start().await;
        Mock::given(path("/device"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "private-device",
                "user_code": "USER-123",
                "verification_uri": format!("{}/verify", server.uri()),
                "expires_in": 60,
                "interval": 1
            })))
            .mount(&server)
            .await;
        Mock::given(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(answer))
            .expect(1)
            .mount(&server)
            .await;
        let (_home, _, account) = fixture("device");
        let base = server.uri();
        let shown = tokio::task::spawn_blocking(move || {
            let client = OAuthClient::new("app", &format!("{base}/token")).unwrap();
            let device = format!("{base}/device");
            let result = client.sign_in_device(&account, &device, |_, _| Ok(()), |_| ());
            refused(&account, result)
        })
        .await
        .unwrap();
        assert_eq!(shown, reason);
    }
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client plays the browser, on a thread that the test joins"
)]
async fn a_sign_in_names_an_endpoint_that_fails_before_it_answers() {
    let busy = MockServer::start().await;
    Mock::given(path("/private"))
        .respond_with(ResponseTemplate::new(503).set_body_string("private"))
        .mount(&busy)
        .await;
    for (base, reason) in [
        (
            closed_port(),
            "the request to the OAuth endpoint failed: connection refused",
        ),
        (busy.uri(), "the OAuth service is temporarily unavailable"),
    ] {
        let (_home, _, account) = fixture("endpoint");
        let (device, browser) = tokio::task::spawn_blocking(move || {
            let endpoint = format!("{base}/private");
            let client = OAuthClient::new("app", &endpoint).unwrap();
            let device = client.sign_in_device(&account, &endpoint, |_, _| Ok(()), |_| ());
            let device = refused(&account, device);
            let mut callback = None;
            let browser = client.sign_in_browser(&account, &endpoint, |url| {
                let args = fields(url.query().unwrap().as_bytes());
                let mut redirect = Url::parse(&args["redirect_uri"]).unwrap();
                redirect
                    .query_pairs_mut()
                    .append_pair("state", &args["state"])
                    .append_pair("code", "private-code");
                callback = Some(thread::spawn(move || {
                    reqwest::blocking::get(redirect).unwrap().status()
                }));
                Ok(())
            });
            assert_eq!(callback.unwrap().join().unwrap(), 200);
            (device, refused(&account, browser))
        })
        .await
        .unwrap();
        assert_eq!([device.as_str(), browser.as_str()], [reason, reason]);
    }
}

/// What a device sign-in did while nobody waited in real time.
#[derive(Debug, PartialEq)]
struct Waited {
    /// The error, if no grant was stored.
    error: Option<String>,
    /// What the person was told while the sign-in went on.
    told: Vec<String>,
    /// The pause after each poll, in seconds.
    pauses: Vec<u64>,
}

/// Signs in with a code that lives for `lifetime` seconds and that the service
/// lets a client poll every `interval` seconds. A pause takes no time, and
/// moves the clock that the sign-in reads. No pause may go past the end of the
/// code, which is one millisecond after its lifetime (#1543).
async fn wait_for_token(token_url: String, lifetime: u64, interval: u64) -> Waited {
    let server = MockServer::start().await;
    Mock::given(path("/device"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "private-device",
            "user_code": "USER-123",
            "verification_uri": format!("{}/verify", server.uri()),
            "expires_in": lifetime,
            "interval": interval
        })))
        .expect(1)
        .mount(&server)
        .await;
    let device_url = HttpEndpoint::new(&format!("{}/device", server.uri())).unwrap();
    let (_home, _, account) = fixture("device");
    tokio::task::spawn_blocking(move || {
        let clock = at(1_000);
        let account = account.with_clock(Arc::<ManualClock>::clone(&clock));
        let mut told = Vec::new();
        let pauses = Mutex::new(Vec::new());
        let result = OAuthClient::new("app", &token_url)
            .unwrap()
            .sign_in_device_with(
                &account,
                device_url,
                |_, _| Ok(()),
                |failure| {
                    let debug = format!("{failure:?}");
                    assert!(!debug.contains("private"), "{debug}");
                    told.push(ErrorChain::new(failure).to_string());
                },
                |pause| {
                    clock.advance(pause);
                    let end = Timestamp::from_unix_secs(1_000)
                        .saturating_add(Duration::from_secs(lifetime))
                        .saturating_add(Duration::from_millis(1));
                    assert!(clock.now() <= end, "{pause:?} goes past the end");
                    pauses.lock().unwrap().push(pause.as_secs());
                },
            );
        let error = match result {
            Ok(()) => {
                let token = account.access_token().unwrap().unwrap();
                assert_eq!(token.expose_secret(), "device-access");
                None
            }
            failed => Some(refused(&account, failed)),
        };
        Waited {
            error,
            told,
            pauses: pauses.into_inner().unwrap(),
        }
    })
    .await
    .unwrap()
}

/// [`wait_for_token`] with a token endpoint that gives `answers` in turn, and
/// then repeats the last one.
async fn wait_for_answers(answers: Vec<ResponseTemplate>, lifetime: u64, interval: u64) -> Waited {
    let server = MockServer::start().await;
    let polls = AtomicUsize::new(0);
    Mock::given(path("/private"))
        .respond_with(move |_: &Request| {
            let poll = polls.fetch_add(1, Ordering::SeqCst);
            answers[poll.min(answers.len() - 1)].clone()
        })
        .mount(&server)
        .await;
    wait_for_token(format!("{}/private", server.uri()), lifetime, interval).await
}

fn busy() -> ResponseTemplate {
    ResponseTemplate::new(503).set_body_string("private")
}

fn pending() -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({"error": "authorization_pending"}))
}

fn slow_down() -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({"error": "slow_down"}))
}

fn token() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({"access_token": "device-access", "token_type": "bearer"}))
}

/// It said only "OAuth sign-in timed out", and nothing before that (#1496).
#[tokio::test]
async fn a_device_sign_in_tells_who_waits_that_the_token_endpoint_is_unreachable() {
    let reason = "the request to the OAuth endpoint failed: connection refused";
    let waited = wait_for_token(format!("{}/private?private", closed_port()), 40, 5).await;
    assert_eq!(
        waited,
        Waited {
            error: Some(reason.to_owned()),
            told: vec![reason.to_owned()],
            pauses: vec![10, 10, 10, 10, 0],
        }
    );
}

#[tokio::test]
async fn a_device_sign_in_outlives_failed_polls_and_ends_with_the_last_result() {
    let large = || ResponseTemplate::new(200).set_body_string("private ".repeat(150_000));
    let unavailable = "the OAuth service is temporarily unavailable";
    let too_large = "the request to the OAuth endpoint failed: the response is too large";
    for (answers, error, told, pauses) in [
        // A failure that passes, twice.
        (
            vec![busy(), busy(), pending(), busy(), token()],
            None,
            vec![unavailable; 2],
            vec![10; 4],
        ),
        // The code expires while the endpoint answers.
        (
            vec![busy(), pending()],
            Some("OAuth sign-in timed out"),
            vec![unavailable],
            vec![10, 10, 10, 10, 0],
        ),
        // The code expires while the endpoint fails.
        (
            vec![pending(), busy()],
            Some(unavailable),
            vec![unavailable],
            vec![5, 10, 10, 10, 5],
        ),
        // A failure that cannot pass.
        (vec![large()], Some(too_large), vec![], vec![]),
        (
            vec![busy(), large()],
            Some(too_large),
            vec![unavailable],
            vec![10],
        ),
    ] {
        let waited = wait_for_answers(answers, 40, 5).await;
        assert_eq!(
            waited,
            Waited {
                error: error.map(str::to_owned),
                told: told.into_iter().map(str::to_owned).collect(),
                pauses,
            }
        );
    }
}

/// One failed poll cut the pause to 10 s, and an interval of 0 gave none (#1514).
#[tokio::test]
async fn a_device_sign_in_never_polls_sooner_than_the_service_allows() {
    for (interval, answers, pauses) in [
        // A long interval, then raised.
        (
            30,
            vec![busy(), pending(), slow_down(), busy(), token()],
            vec![30, 30, 35, 35],
        ),
        // `slow_down` raises the pause past the limit of `oauth2`.
        (
            5,
            vec![
                slow_down(),
                slow_down(),
                slow_down(),
                busy(),
                pending(),
                slow_down(),
                token(),
            ],
            vec![10, 15, 20, 20, 20, 25],
        ),
        // `slow_down` raises a pause that a failure had raised already.
        (
            5,
            vec![busy(), slow_down(), busy(), token()],
            vec![10, 15, 15],
        ),
        // No interval to speak of.
        (
            0,
            vec![pending(), busy(), busy(), slow_down(), token()],
            vec![5, 5, 5, 10],
        ),
        // A short interval is still the service's choice.
        (1, vec![pending(), busy(), token()], vec![1, 2]),
    ] {
        let waited = wait_for_answers(answers, 600, interval).await;
        assert_eq!((waited.error, waited.pauses), (None, pauses), "{interval}");
    }
}

/// The whole pause was slept, however long, before the sign-in said that the
/// code had expired. A `slow_down` answer to the largest one panicked (#1543).
#[tokio::test]
async fn a_device_sign_in_ends_with_its_code_whatever_pause_the_service_asks_for() {
    let expired = Some("OAuth sign-in timed out".to_owned());
    let refused = Some("the OAuth token exchange failed".to_owned());
    for (lifetime, interval, answer, error, pauses) in [
        // The first pause is longer than the code lives.
        (40, 1_000_000, pending(), expired.clone(), vec![40]),
        (40, 1_000_000, slow_down(), expired.clone(), vec![40]),
        // A later one goes past the end.
        (40, 15, pending(), expired.clone(), vec![15, 15, 10]),
        (40, 15, slow_down(), expired.clone(), vec![20, 20]),
        (0, 5, pending(), expired, vec![0]),
        // The numbers that `oauth2` cannot count with.
        (40, u64::MAX, slow_down(), refused.clone(), vec![]),
        (u64::MAX, u64::MAX, slow_down(), refused, vec![]),
    ] {
        let waited = wait_for_answers(vec![answer], lifetime, interval).await;
        assert_eq!(
            (waited.error, waited.pauses),
            (error, pauses),
            "{lifetime} {interval}"
        );
    }
    // A code that lives for longer than a clock can count still gives a grant.
    let waited = wait_for_answers(vec![pending(), token()], u64::MAX, 5).await;
    assert_eq!((waited.error, waited.pauses), (None, vec![5]));
}

#[test]
fn a_damaged_record_is_refused_without_its_text() {
    let (_home, _, account) = fixture("damaged");
    let damaged = r#"{"client_id":"app","token_url":"https://issuer.example/token","access_token":"private-access","expires_at":"private-refresh"}"#;
    account
        .store
        .add(&account.name, &Secret::new(damaged))
        .unwrap();
    let error = account.access_token().unwrap_err();
    assert!(matches!(error, OAuthError::Record), "{error:?}");
    let shown = format!("{error:?} {}", ErrorChain::new(&error));
    assert!(!shown.contains("private"), "{shown}");
}

proptest::proptest! {
    #[test]
    fn freshness_moves_from_usable_to_due_to_refresh_for_each_positive_lifetime(seconds in 2_u64..200_000) {
        let client = OAuthClient::new("id", "https://issuer.example/token").unwrap();
        let response: BasicTokenResponse = serde_json::from_value(json!({
            "access_token": "sample",
            "refresh_token": "refresh",
            "token_type": "bearer",
            "expires_in": seconds
        })).unwrap();
        let record = Record::from_response(&client, &response, None, Timestamp::from_unix_secs(100)).unwrap();
        let due = record.refresh_at.unwrap();
        let expiry = record.expires_at.unwrap();
        proptest::prop_assert!(100 < due && due < expiry);
        proptest::prop_assert_eq!(expiry, 100 + seconds);
        let due = Timestamp::from_unix_secs(i64::try_from(due).unwrap());
        let before = Timestamp::from_millis(due.as_millis() - 1);
        proptest::prop_assert!(record.is_fresh(before).unwrap());
        proptest::prop_assert!(!record.is_fresh(due).unwrap());
        proptest::prop_assert!(!record.is_fresh(Timestamp::from_unix_secs(i64::try_from(expiry).unwrap())).unwrap());
    }
}

#[test]
fn token_records_round_trip_through_the_native_vault_byte_for_byte() {
    let (_dir, _store, account) = fixture("history");
    for frozen in [
        concat!(
            r#"{"client_id":"id","token_url":"https://issuer.example/token","#,
            r#""resource":"https://service.example","scopes":["r","w"],"#,
            r#""access_token":"quoted\"token","refresh_token":"a\\b\nc","#,
            r#""expires_at":1100,"refresh_at":1090}"#
        ),
        concat!(
            r#"{"client_id":"id","token_url":"https://issuer.example/token","#,
            r#""access_token":"二","refresh_token":null,"expires_at":null,"refresh_at":null}"#
        ),
    ] {
        account
            .store
            .add(&account.name, &Secret::new(frozen))
            .unwrap();
        let record = account.read().unwrap().unwrap();
        account.save(&record).unwrap();
        let saved = account.store.get(&account.name).unwrap().unwrap();
        assert_eq!(saved.expose_secret(), frozen);
    }
}

#[test]
fn a_legacy_grant_can_omit_the_refresh_field() {
    let stored = r#"{"client_id":"id","token_url":"https://issuer.example/token","access_token":"synthetic"}"#;
    let record: Record = serde_json::from_str(stored).unwrap();
    assert!(record.refresh_token.is_none());
    assert_eq!(record.access_token.expose_secret(), "synthetic");
    let encoded = serde_json::to_value(&record).unwrap();
    assert_eq!(encoded.get("refresh_token"), Some(&serde_json::Value::Null));
}

#[test]
fn records_keep_whole_seconds_and_freshness_compares_milliseconds() {
    let client = OAuthClient::new("id", "https://ISSUER.example:443/token?tenant=1").unwrap();
    let response = |refresh: bool| -> BasicTokenResponse {
        let mut body = json!({"access_token": "sample", "token_type": "bearer", "expires_in": 100});
        if refresh {
            body["refresh_token"] = json!("refresh");
        }
        serde_json::from_value(body).unwrap()
    };
    // A grant that arrives part way through a second stores whole seconds,
    // rounded down, and the stored JSON keeps its numbers.
    let record = Record::from_response(
        &client,
        &response(true),
        None,
        Timestamp::from_millis(1_000_999),
    )
    .unwrap();
    assert_eq!(
        (record.expires_at, record.refresh_at),
        (Some(1_100), Some(1_090))
    );
    let stored = serde_json::to_value(&record).unwrap();
    let frozen = concat!(
        r#"{"client_id":"id","token_url":"https://issuer.example/token?tenant=1","#,
        r#""access_token":"sample","refresh_token":"refresh","expires_at":1100,"refresh_at":1090}"#
    );
    assert_eq!(serde_json::to_string(&record).unwrap(), frozen);
    let reopened: Record = serde_json::from_str(frozen).unwrap();
    let registration = OAuthClient::new(&reopened.client_id, &reopened.token_url).unwrap();
    assert_eq!(registration.token_url, client.token_url);
    assert_eq!(
        (&stored["expires_at"], &stored["refresh_at"]),
        (&json!(1_100), &json!(1_090))
    );
    assert!(record.is_fresh(Timestamp::from_millis(1_089_999)).unwrap());
    assert!(!record.is_fresh(Timestamp::from_millis(1_090_000)).unwrap());

    // Without a refresh token the expiry decides, and an expired grant fails.
    let record = Record::from_response(
        &client,
        &response(false),
        None,
        Timestamp::from_unix_secs(1_000),
    )
    .unwrap();
    assert!(record.is_fresh(Timestamp::from_millis(1_099_999)).unwrap());
    assert!(matches!(
        record.is_fresh(Timestamp::from_unix_secs(1_100)),
        Err(OAuthError::Expired)
    ));

    // A clock before the epoch stores 0 rather than wrapping, and a stored
    // time past the range of `Timestamp` is never reached.
    let record = Record::from_response(
        &client,
        &response(true),
        None,
        Timestamp::from_unix_secs(-1_000),
    )
    .unwrap();
    assert_eq!((record.expires_at, record.refresh_at), (Some(0), Some(0)));
    let record = Record::from_response(&client, &response(true), None, Timestamp::MAX).unwrap();
    let last = u64::try_from(Timestamp::MAX.as_unix_secs()).unwrap();
    assert_eq!(
        (record.expires_at, record.refresh_at),
        (Some(last), Some(last))
    );
    let mut forever = record;
    forever.refresh_at = Some(u64::MAX);
    assert!(
        forever
            .is_fresh(Timestamp::from_millis(i64::MAX - 1))
            .unwrap()
    );
}

#[test]
fn an_account_stamps_new_grants_and_decides_freshness_by_its_clock() {
    let (_home, store, account) = fixture("clocked");
    let clock = at(1_000);
    let account = account.with_clock(Arc::<ManualClock>::clone(&clock));
    let client = OAuthClient::new("id", "https://issuer.example/token").unwrap();
    let response: BasicTokenResponse = serde_json::from_value(
        json!({"access_token": "sample", "token_type": "bearer", "expires_in": 100}),
    )
    .unwrap();
    account.replace(&client, &response).unwrap();
    let record = account.read().unwrap().unwrap();
    assert_eq!(record.expires_at, Some(1_100));
    assert_eq!(
        account.access_token().unwrap().unwrap().expose_secret(),
        "sample"
    );
    clock.advance(Duration::from_secs(100));
    assert!(matches!(account.access_token(), Err(OAuthError::Expired)));
    // The same record read by the system's clock expired long ago.
    assert!(matches!(
        OAuthAccount::new(&store, "clocked".parse().unwrap()).access_token(),
        Err(OAuthError::Expired)
    ));
}

#[tokio::test]
async fn a_resolver_refreshes_an_oauth_grant_when_its_clock_reaches_the_refresh_time() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(|request: &Request| {
            assert_eq!(fields(&request.body)["refresh_token"], "stored-refresh");
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "refreshed-access",
                "token_type": "bearer",
                "expires_in": 100,
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let (_home, store, account) = fixture("service");
    account
        .save(&Record {
            client_id: "app".into(),
            resource: None,
            scopes: Vec::new(),
            token_url: format!("{}/token", server.uri()),
            access_token: "stored-access".into(),
            refresh_token: Some("stored-refresh".into()),
            expires_at: Some(20),
            refresh_at: Some(18),
        })
        .unwrap();
    tokio::task::spawn_blocking(move || {
        let clock = at(17);
        let resolver =
            CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new(), None)
                .with_store(store)
                .with_clock(Arc::<ManualClock>::clone(&clock));
        let credential = resolver.resolve(&"service".into()).unwrap();
        assert_eq!(credential.key.expose_secret(), "stored-access");
        assert_eq!(credential.source, KeySource::OAuth(account.clone()));

        clock.set(Timestamp::from_unix_secs(18));
        let credential = resolver.resolve(&"service".into()).unwrap();
        assert_eq!(credential.key.expose_secret(), "refreshed-access");
        assert_eq!(credential.source, KeySource::OAuth(account.clone()));
        let record = account.read().unwrap().unwrap();
        assert_eq!(
            (record.expires_at, record.refresh_at),
            (Some(118), Some(108))
        );
    })
    .await
    .unwrap();
}

#[test]
fn a_resolver_reports_an_expired_oauth_grant_by_its_clock_and_passes_the_clock_on() {
    let (_home, store, account) = fixture("service");
    account
        .save(&Record {
            client_id: "app".into(),
            resource: None,
            scopes: Vec::new(),
            token_url: "https://issuer.example/token".into(),
            access_token: "stored-access".into(),
            refresh_token: None,
            expires_at: Some(20),
            refresh_at: Some(18),
        })
        .unwrap();
    let clock = at(19);
    let system = CredentialResolver::with_env(CredentialsConfig::default(), BTreeMap::new(), None)
        .with_store(store);
    let resolver = system.clone().with_clock(Arc::<ManualClock>::clone(&clock));
    let credential = resolver.resolve(&"service".into()).unwrap();
    assert_eq!(credential.key.expose_secret(), "stored-access");
    let KeySource::OAuth(returned) = credential.source else {
        panic!("resolved from {}", credential.source);
    };
    assert_eq!(
        returned.access_token().unwrap().unwrap().expose_secret(),
        "stored-access"
    );

    clock.set(Timestamp::from_unix_secs(20));
    assert!(matches!(
        resolver.resolve(&"service".into()),
        Err(CredentialError::OAuth(OAuthError::Expired))
    ));
    assert!(matches!(returned.access_token(), Err(OAuthError::Expired)));

    // By the system's clock, the default, the grant expired long ago.
    clock.set(Timestamp::UNIX_EPOCH);
    assert!(resolver.has_credentials(&"service".into()));
    assert!(matches!(
        system.resolve(&"service".into()),
        Err(CredentialError::OAuth(OAuthError::Expired))
    ));
}
