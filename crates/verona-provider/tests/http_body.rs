//! Local-server tests for bounded body reads (#749).

#![cfg(test)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use verona_provider::http::{
    BodyError, HttpClient, HttpConfig, HttpError, HttpResponse, ProxyConfig,
};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LIMIT: usize = 8;

fn client(config: HttpConfig) -> HttpClient {
    HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..config
    })
    .expect("client builds")
}

/// A response from a mock server that answers with `body` and its
/// `content-length`.
async fn declared(body: &[u8]) -> (MockServer, HttpResponse) {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
        .mount(&server)
        .await;
    let client = client(HttpConfig::default());
    let response = client
        .send(client.post(server.uri()))
        .await
        .expect("headers arrive");
    (server, response)
}

/// A response whose body arrives as `chunks`, in chunked transfer encoding
/// with no `content-length`, so its length is known only once it has been
/// read. After the last chunk the server ends the body, or, if `stall`, goes
/// quiet.
#[expect(
    clippy::disallowed_methods,
    reason = "the server thread sends one body and ends by itself, after holding the connection open"
)]
#[expect(
    clippy::let_underscore_must_use,
    reason = "a client that has closed the connection fails the test itself"
)]
async fn chunked(chunks: &[&[u8]], stall: bool, config: HttpConfig) -> HttpResponse {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let mut reply = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
    for chunk in chunks {
        reply.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        reply.extend_from_slice(chunk);
        reply.extend_from_slice(b"\r\n");
    }
    if !stall {
        reply.extend_from_slice(b"0\r\n\r\n");
    }
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(&reply);
        let _ = stream.flush();
        std::thread::sleep(Duration::from_secs(5));
    });
    let client = client(config);
    client
        .send(client.post(format!("http://{addr}/")))
        .await
        .expect("headers arrive")
}

#[tokio::test]
async fn a_declared_body_at_the_limit_is_read() {
    let (_server, response) = declared(b"12345678").await;
    assert_eq!(response.headers()["content-length"], "8");
    let body = response.bytes_limited(LIMIT).await.expect("at the limit");
    assert_eq!(&body[..], b"12345678");
}

#[tokio::test]
async fn a_declared_body_one_byte_over_is_refused_before_reading() {
    let (_server, response) = declared(b"123456789").await;
    let error = response.bytes_limited(LIMIT).await.expect_err("over");
    assert!(
        matches!(error, BodyError::TooLarge { limit: LIMIT }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_streamed_body_at_the_limit_is_read() {
    let response = chunked(&[b"123", b"45", b"678"], false, HttpConfig::default()).await;
    assert_eq!(response.headers().get("content-length"), None);
    let body = response.bytes_limited(LIMIT).await.expect("at the limit");
    assert_eq!(&body[..], b"12345678");
}

#[tokio::test]
async fn a_streamed_body_one_byte_over_is_refused_at_that_chunk() {
    // The server then goes quiet, so reading on would hit the idle timeout
    // instead of ending.
    let config = HttpConfig {
        idle_timeout: Some(Duration::from_secs(2)),
        ..HttpConfig::default()
    };
    let response = chunked(&[b"123", b"45", b"6789"], true, config).await;
    let error = response.bytes_limited(LIMIT).await.expect_err("over");
    assert!(
        matches!(error, BodyError::TooLarge { limit: LIMIT }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_stalled_body_is_a_read_error() {
    let config = HttpConfig {
        idle_timeout: Some(Duration::from_millis(200)),
        ..HttpConfig::default()
    };
    let response = chunked(&[b"1234"], true, config).await;
    let error = response.bytes_limited(LIMIT).await.expect_err("stalls");
    assert!(
        matches!(error, BodyError::Read(HttpError::IdleTimeout { .. })),
        "{error:?}"
    );
}

#[tokio::test]
async fn text_counts_received_bytes_and_decodes_lossily() {
    let response = chunked(&[b"ok \xff", b"\xc3\xa9"], false, HttpConfig::default()).await;
    let text = response.text_limited(6).await.expect("six bytes");
    assert_eq!(text, "ok \u{fffd}\u{e9}");

    let (_server, response) = declared("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}".as_bytes()).await;
    let error = response.text_limited(LIMIT).await.expect_err("ten bytes");
    assert!(
        matches!(error, BodyError::TooLarge { limit: LIMIT }),
        "{error:?}"
    );
}
