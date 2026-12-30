//! An HTTP server that can fail in the middle of an exchange (#1298).
//!
//! `wiremock` always sends a whole response. This server sends the bytes it
//! is given, or closes the connection without an answer.

use serde_json::{Value, json};
use std::net::SocketAddr;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

/// Answer one request on each connection with the bytes that `answer`
/// returns, and close it. A request without a body, such as `GET`, is `null`.
#[expect(
    clippy::disallowed_methods,
    reason = "the server accepts connections until the test's runtime ends"
)]
pub(super) async fn serve(
    answer: impl Fn(&Value) -> Option<String> + Clone + Send + 'static,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let address = listener.local_addr().expect("the bound address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(exchange(stream, answer.clone()));
        }
    });
    address
}

async fn exchange(stream: TcpStream, answer: impl Fn(&Value) -> Option<String>) {
    let mut stream = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        // A client can open a connection and close it without a request.
        if !matches!(stream.read_line(&mut line).await, Ok(1..)) {
            return;
        }
        let line = line.trim_end().to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().expect("a content length");
        }
        if line.is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.expect("the whole body");
    let request = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let Some(response) = answer(&request) {
        stream
            .write_all(response.as_bytes())
            .await
            .expect("send the response");
    }
}

/// A whole response with one extra `header` line.
pub(super) fn response(status: &str, header: &str, body: &str) -> String {
    let length = body.len();
    format!(
        "HTTP/1.1 {status}\r\n{header}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
    )
}

/// The JSON-RPC answer to `request`, with further `headers` that each end in
/// a line break.
pub(super) fn result(request: &Value, result: &Value, headers: &str) -> String {
    let body = json!({"jsonrpc":"2.0", "id":request["id"], "result":result}).to_string();
    response(
        "200 OK",
        &format!("{headers}Content-Type: application/json"),
        &body,
    )
}
