//! Wire-level checks for the shared WebSocket transport (#154).

use super::*;
use crate::{
    error::EventSequenceError,
    event::StopReason,
    http::{ProxyConfig, USER_AGENT},
};
use futures::TryStreamExt;
use proptest::prelude::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{advance, pause, timeout},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Request, Response},
        protocol::frame::{
            CloseFrame, Frame, FrameHeader,
            coding::{Data, OpCode},
        },
    },
};

const PAYLOAD: &str = r#"{"type":"response.create","text":"λ"}"#;

fn client() -> WsClient {
    WsClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        first_byte_timeout: Some(Duration::from_secs(60)),
        idle_timeout: Some(Duration::from_secs(10)),
        ..HttpConfig::default()
    })
    .expect("client")
}

async fn bind() -> (TcpListener, Url) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!(
        "ws://{}/events?test=yes",
        listener.local_addr().expect("address")
    );
    (listener, Url::parse(&url).expect("fixture URL"))
}

async fn pair() -> (WsResponse, WebSocketStream<TcpStream>, CancellationToken) {
    let (listener, url) = bind().await;
    let cancel = CancellationToken::new();
    let mut headers = HeaderMap::new();
    headers.insert("x-fixture", "yes".parse().expect("fixture header"));
    let client = client();
    let send = client.send(url, headers, PAYLOAD.into(), cancel.clone());
    let accept = async {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut socket = accept_hdr_async(tcp, |request: &Request, mut response: Response| {
            assert_eq!(
                request.uri().path_and_query().expect("target").as_str(),
                "/events?test=yes"
            );
            assert_eq!(request.headers()[header::USER_AGENT], USER_AGENT);
            assert_eq!(request.headers()["x-fixture"], "yes");
            response
                .headers_mut()
                .insert("request-id", "fixture".parse().expect("id"));
            Ok(response)
        })
        .await
        .expect("handshake");
        assert_eq!(
            socket.next().await.transpose().expect("read"),
            Some(Message::text(PAYLOAD))
        );
        socket
    };
    let (response, peer) = tokio::join!(send, accept);
    let response = response.expect("send");
    assert_eq!(response.request_id(), Some(&"fixture".into()));
    (response, peer, cancel)
}

#[tokio::test]
async fn fragments_control_frames_and_multiline_messages_keep_application_boundaries() {
    let (response, mut peer, _) = pair().await;
    let mut events = response.into_events();
    let serve = async {
        let first = Frame::message(vec![0xce], OpCode::Data(Data::Text), false);
        let last = Frame::message(vec![0xbb], OpCode::Data(Data::Continue), true);
        peer.send(Message::Frame(first)).await.expect("fragment");
        peer.send(Message::Ping("hi".into())).await.expect("ping");
        assert_eq!(
            peer.next().await.transpose().expect("pong"),
            Some(Message::Pong("hi".into()))
        );
        peer.send(Message::Frame(last)).await.expect("continuation");
        peer.send(Message::Pong("hello".into()))
            .await
            .expect("pong");
        peer.send(Message::binary("data: second\n\nevent: third"))
            .await
            .expect("binary");
        peer.close(None).await.expect("close");
    };
    let read = async {
        for data in ["λ", "data: second\n\nevent: third"] {
            assert_eq!(
                events.try_next().await.expect("event"),
                Some(SseEvent {
                    event: "message".into(),
                    data: data.into(),
                    id: String::new(),
                })
            );
        }
        assert!(events.next().await.is_none());
    };
    timeout(Duration::from_secs(10), async { tokio::join!(serve, read) })
        .await
        .expect("exchange");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn utf8_payloads_round_trip_at_every_fragment_boundary(
        data in ".{0,96}", split in any::<usize>(), binary in any::<bool>()
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let received = runtime.block_on(async {
            let (response, mut peer, _) = pair().await;
            let (head, tail) = data.as_bytes().split_at(split % (data.len() + 1));
            let kind = if binary { Data::Binary } else { Data::Text };
            for (chunk, opcode, last) in [(head, kind, false), (tail, Data::Continue, true)] {
                let frame = Frame::message(chunk.to_vec(), OpCode::Data(opcode), last);
                peer.send(Message::Frame(frame)).await.expect("fragment");
            }
            response.into_events().try_next().await.expect("read").expect("one message").data
        });
        prop_assert_eq!(received, data);
    }
}

#[tokio::test]
async fn timeout_includes_upgrade_and_first_application_data() {
    let (listener, url) = bind().await;
    let client = client();
    let send = client.send(
        url,
        HeaderMap::new(),
        PAYLOAD.into(),
        CancellationToken::new(),
    );
    let hold = async {
        let (peer, _) = listener.accept().await.expect("peer");
        pause();
        advance(Duration::from_secs(61)).await;
        peer
    };
    let (result, _peer) = tokio::join!(send, hold);
    let error = result.expect_err("upgrade timeout");
    assert_eq!(error, network("WebSocket upgrade timed out", None));

    tokio::time::resume();
    let (response, mut peer, _) = pair().await;
    peer.send(Message::Ping("hi".into())).await.expect("ping");
    let mut events = response.into_events();
    pause();
    let mut next = events.next();
    assert!(futures::poll!(&mut next).is_pending());
    advance(Duration::from_secs(61)).await;
    assert_eq!(
        next.await,
        Some(Err(network(
            "first WebSocket message timed out",
            Some(&"fixture".into())
        )))
    );
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn idle_timeout_restarts_after_data_and_terminates_once() {
    let (response, mut peer, _) = pair().await;
    let mut events = response.into_events();
    // Each delivered message starts a new idle interval. Consume actual
    // network I/O with the clock running, then advance the pending timer.
    for text in ["one", "two"] {
        peer.send(Message::text(text)).await.expect("send");
        assert_eq!(
            events.try_next().await.expect("event").expect("data").data,
            text
        );
        pause();
        advance(Duration::from_secs(6)).await;
        tokio::time::resume();
    }
    pause();
    let mut next = events.next();
    assert!(futures::poll!(&mut next).is_pending());
    advance(Duration::from_secs(9)).await;
    assert!(futures::poll!(&mut next).is_pending());
    advance(Duration::from_secs(2)).await;
    assert_eq!(
        next.await,
        Some(Err(network(
            "WebSocket stream stalled",
            Some(&"fixture".into())
        )))
    );
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn cancellation_stops_pending_upgrade_or_receive_without_retry() {
    let (listener, url) = bind().await;
    let cancel = CancellationToken::new();
    let client = client();
    let send = client.send(
        url.clone(),
        HeaderMap::new(),
        PAYLOAD.into(),
        cancel.clone(),
    );
    let stop = async {
        let (peer, _) = listener.accept().await.expect("peer");
        cancel.cancel();
        peer
    };
    let (response, _peer) = tokio::join!(send, stop);
    assert_eq!(response.expect_err("upgrade"), ProviderError::Cancelled);
    let already_cancelled = client
        .send(url, HeaderMap::new(), PAYLOAD.into(), cancel)
        .await;
    assert_eq!(
        already_cancelled.expect_err("preflight"),
        ProviderError::Cancelled
    );

    let (response, _peer, cancel) = pair().await;
    let mut events = response.into_events();
    let mut next = events.next();
    assert!(futures::poll!(&mut next).is_pending());
    cancel.cancel();
    assert_eq!(next.await, Some(Err(ProviderError::Cancelled)));
    assert!(events.next().await.is_none());
}

/// The error of a request to `url` that never gets a response.
async fn refused(url: Url) -> ProviderError {
    client()
        .send(
            url,
            HeaderMap::new(),
            PAYLOAD.into(),
            CancellationToken::new(),
        )
        .await
        .expect_err("no connection")
}

#[tokio::test]
async fn a_failed_connection_keeps_its_cause_and_leaves_out_the_url() {
    let (listener, mut url) = bind().await;
    drop(listener);
    url.set_query(Some("key=private"));
    let error = refused(url).await;
    assert!(matches!(error, ProviderError::Network { .. }));
    assert!(error.is_retryable());
    let text = error.to_string();
    assert!(
        text.starts_with("network error: WebSocket connection failed: "),
        "{text}"
    );
    let refusal = std::io::Error::from(std::io::ErrorKind::ConnectionRefused).to_string();
    assert!(
        text.to_lowercase().contains(&refusal.to_lowercase()),
        "{text}"
    );
    assert!(
        !format!("{error:?} {text}").contains("private"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_connection_lost_without_a_close_frame_keeps_its_cause() {
    let (response, peer, _) = pair().await;
    drop(peer);
    let error = response
        .into_events()
        .try_next()
        .await
        .expect_err("the peer is gone");
    let detail = error.detail().expect("a detail");
    assert_eq!(detail.request_id, Some("fixture".into()));
    let cause = detail
        .message
        .strip_prefix("WebSocket read failed: ")
        .expect("a cause");
    assert_eq!(
        cause,
        "WebSocket protocol error: Connection reset without closing handshake"
    );
}

#[tokio::test]
async fn a_failed_write_keeps_its_cause() {
    let (mut response, mut peer, _) = pair().await;
    peer.close(None).await.expect("close");
    assert_eq!(response.receive().await, Ok(None));
    let error = response
        .connection
        .send("private".into(), CancellationToken::new())
        .await
        .expect_err("the connection is closed");
    let detail = error.detail().expect("a detail");
    assert_eq!(detail.request_id, Some("fixture".into()));
    let cause = detail.message.strip_prefix("WebSocket write failed: ");
    assert!(cause.is_some_and(|cause| !cause.is_empty()), "{error:?}");
    assert!(!format!("{error:?}").contains("private"));
}

async fn reject(reply: &str) -> ProviderError {
    reject_with(client(), reply).await
}

async fn reject_with(client: WsClient, reply: &str) -> ProviderError {
    let (listener, url) = bind().await;
    let send = client.send(
        url,
        HeaderMap::new(),
        PAYLOAD.into(),
        CancellationToken::new(),
    );
    let serve = async {
        let (peer, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(peer);
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).await.expect("read handshake"),
                0
            );
            if line == "\r\n" {
                break;
            }
        }
        reader
            .get_mut()
            .write_all(reply.as_bytes())
            .await
            .expect("reply");
    };
    let (result, ()) = tokio::join!(send, serve);
    result.expect_err("rejected")
}

#[tokio::test]
async fn invalid_handshake_and_provider_status_do_not_echo_bodies_or_follow_redirects() {
    let invalid = reject("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: wrong\r\n\r\n").await;
    assert_eq!(invalid, network("invalid WebSocket handshake", None));

    let quota = reject("HTTP/1.1 429 Too Many Requests\r\nX-Request-Id: r1\r\nRetry-After: 13\r\nContent-Length: 7\r\n\r\nprivate").await;
    assert!(matches!(quota, ProviderError::RateLimited { .. }));
    assert_eq!(quota.retry_after(), Some(Duration::from_secs(13)));
    assert_eq!(
        quota.detail().expect("status").request_id,
        Some("r1".into())
    );
    assert!(!format!("{quota:?}").contains("private"));

    let redirect = reject("HTTP/1.1 307 Temporary Redirect\r\nLocation: /again\r\n\r\n").await;
    assert_eq!(redirect.detail().expect("status").status, Some(307));
    assert!(!redirect.is_retryable());
}

#[tokio::test]
async fn a_refused_upgrade_maps_like_any_other_rejected_request() {
    for (status, header, kind) in [
        ("403 Forbidden", "X-Should-Retry: true", "auth"),
        ("408 Request Timeout", "X-Test: 1", "network"),
        ("408 Request Timeout", "X-Should-Retry: false", "network"),
        ("409 Conflict", "X-Test: 1", "server"),
        ("426 Upgrade Required", "X-Test: 1", "invalid_request"),
        ("426 Upgrade Required", "X-Should-Retry: true", "overloaded"),
        (
            "429 Too Many Requests",
            "X-Should-Retry: false",
            "rate_limited",
        ),
        ("500 Internal Server Error", "X-Test: 1", "server"),
        (
            "500 Internal Server Error",
            "X-Should-Retry: false",
            "server",
        ),
        ("501 Not Implemented", "X-Test: 1", "invalid_request"),
        ("503 Service Unavailable", "X-Test: 1", "overloaded"),
        (
            "503 Service Unavailable",
            "X-Should-Retry: false",
            "overloaded",
        ),
    ] {
        let reply = format!(
            "HTTP/1.1 {status}\r\n{header}\r\nX-Request-Id: r1\r\nRetry-After: 13\r\nContent-Length: 0\r\n\r\n"
        );
        let error = reject(&reply).await;
        assert_eq!(error.kind(), kind, "{status} {header}");
        let detail = error.detail().expect("a detail");
        assert_eq!(detail.status, status[..3].parse().ok());
        assert_eq!(detail.request_id, Some("r1".into()));
        let hint = matches!(kind, "rate_limited" | "overloaded").then_some(Duration::from_secs(13));
        assert_eq!(error.retry_after(), hint, "{status} {header}");
        let retried =
            header != "X-Should-Retry: false" && !matches!(kind, "auth" | "invalid_request");
        assert_eq!(error.is_retryable(), retried, "{status} {header}");
    }
}

#[tokio::test]
async fn a_refused_upgrade_measures_its_retry_after_date_from_the_client_clock() {
    // Thirty seconds after the client's clock, and long before the system's.
    let clock = verona_types::time::ManualClock::new(Timestamp::from_unix_secs(784_111_747));
    let quota = reject_with(
        client().with_clock(Arc::new(clock)),
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: Sun, 06 Nov 1994 08:49:37 GMT\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert!(matches!(quota, ProviderError::RateLimited { .. }));
    assert_eq!(quota.retry_after(), Some(Duration::from_secs(30)));
}

#[tokio::test]
async fn invalid_arguments_fail_before_dispatch() {
    let client = client();
    for address in [
        "http://localhost/",
        "ws://localhost/#test",
        "wss://name@localhost",
    ] {
        let url = Url::parse(address).expect("url");
        let result = client
            .send(
                url,
                HeaderMap::new(),
                PAYLOAD.into(),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(ProviderError::InvalidRequest(_))));
    }
    for name in [
        header::HOST,
        header::CONNECTION,
        header::UPGRADE,
        header::SEC_WEBSOCKET_PROTOCOL,
        header::SEC_WEBSOCKET_KEY,
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(name, "conflict".parse().expect("fixture header"));
        let result = client
            .send(
                Url::parse("ws://localhost/").expect("url"),
                headers,
                PAYLOAD.into(),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(result, Err(ProviderError::InvalidRequest(_))));
    }
}

#[tokio::test]
async fn oversized_message_is_rejected_before_waiting_for_its_body() {
    let (response, mut peer, _) = pair().await;
    let mut header = Vec::new();
    FrameHeader {
        opcode: OpCode::Data(Data::Binary),
        ..FrameHeader::default()
    }
    .format(MAX_MESSAGE_BYTES as u64 + 1, &mut header)
    .expect("frame header");
    peer.get_mut()
        .write_all(&header)
        .await
        .expect("write header");
    let mut events = response.into_events();
    let result = timeout(Duration::from_secs(5), events.try_next())
        .await
        .expect("no body required");
    let expected = format!(
        "WebSocket read failed: Space limit exceeded: Message too long: {} > {MAX_MESSAGE_BYTES}",
        MAX_MESSAGE_BYTES + 1
    );
    assert_eq!(result, Err(network(expected, Some(&"fixture".into()))));
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn invalid_data_and_abnormal_close_end_the_stream_with_one_error() {
    for (message, expected) in [
        (
            Message::binary([b"private", &[0xff][..]].concat()),
            "non-UTF-8 WebSocket message: UTF-8 encoding error: \
             invalid utf-8 sequence of 1 bytes from index 7",
        ),
        (
            Message::Close(Some(CloseFrame {
                code: CloseCode::Error,
                reason: "private".into(),
            })),
            "abnormal WebSocket close",
        ),
    ] {
        let (response, mut peer, _) = pair().await;
        peer.send(message).await.expect("write");
        let mut events = response.into_events();
        let err = events.try_next().await.expect_err("malformed or closed");
        assert!(matches!(err, ProviderError::Network { .. }));
        let detail = err.detail().expect("error");
        assert_eq!(detail.request_id, Some("fixture".into()));
        assert_eq!(detail.message, expected);
        assert!(!format!("{err:?}").contains("private"));
        assert!(events.next().await.is_none());
    }
}

#[derive(Default)]
struct Decoder {
    finished: bool,
}

impl SseDecoder for Decoder {
    fn decode(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>> {
        let event = match frame.data.as_str() {
            "start" => ProviderEvent::ResponseStart {
                response_id: Some("call".into()),
                model: None,
            },
            "stop" => {
                self.finished = true;
                ProviderEvent::Stop {
                    reason: StopReason::EndTurn,
                }
            }
            _ => return Err(network("bad data", None)),
        };
        Ok(vec![event])
    }
    fn is_finished(&self) -> bool {
        self.finished
    }
    fn finish(&mut self) -> Result<()> {
        self.finished
            .then_some(())
            .ok_or_else(|| network("incomplete", None))
    }
    fn sequence_error(&self, _: EventSequenceError) -> ProviderError {
        network("bad sequence", None)
    }
}

#[tokio::test]
async fn shared_decoder_stops_at_the_terminal_event_while_the_socket_is_open() {
    let (response, mut peer, _) = pair().await;
    let mut decoded = response.decode(Decoder::default());
    peer.send(Message::text("start")).await.expect("start");
    peer.send(Message::text("stop")).await.expect("stop");
    let first = decoded.try_next().await.expect("start");
    assert!(matches!(first, Some(ProviderEvent::ResponseStart { .. })));
    assert_eq!(
        decoded.try_next().await.expect("stop"),
        Some(ProviderEvent::Stop {
            reason: StopReason::EndTurn
        })
    );
    assert!(decoded.next().await.is_none());
}

#[tokio::test]
async fn decoder_keeps_partial_output_on_cancellation_or_early_close() {
    for cancelled in [true, false] {
        let (response, mut peer, cancel) = pair().await;
        let mut decoded = response.decode(Decoder::default());
        peer.send(Message::text("start")).await.expect("start");
        assert!(decoded.try_next().await.expect("read").is_some());
        let expected = if cancelled {
            cancel.cancel();
            ProviderError::Cancelled
        } else {
            peer.close(None).await.expect("close");
            network("incomplete", None)
        };
        let Some(Err(ProviderError::StreamInterrupted {
            cause,
            decoded: partial,
        })) = decoded.next().await
        else {
            panic!("expected interruption");
        };
        assert_eq!(*cause, expected);
        assert_eq!(partial.response_id.as_deref(), Some("call"));
        assert!(decoded.next().await.is_none());
    }
}

#[tokio::test]
async fn only_a_successfully_drained_response_can_start_another_turn() {
    let (response, mut peer, first) = pair().await;
    let mut idle = None;
    let events = response.decode_turn(Decoder::default(), |connection, decoded| {
        assert_eq!(decoded.response_id.as_deref(), Some("call"));
        idle = Some(connection);
    });
    peer.send(Message::text("start")).await.expect("start");
    peer.send(Message::text("stop")).await.expect("stop");
    assert_eq!(
        events.try_collect::<Vec<_>>().await.expect("drain").len(),
        2
    );
    first.cancel();
    let response = idle
        .take()
        .expect("connection")
        .send("next".into(), CancellationToken::new())
        .await
        .expect("reuse");
    assert_eq!(
        peer.try_next().await.expect("turn"),
        Some(Message::text("next"))
    );
    assert_eq!(response.request_id(), Some(&"fixture".into()));
    peer.send(Message::text("start")).await.expect("start");
    peer.send(Message::text("invalid"))
        .await
        .expect("bad frame");
    let mut events = response.decode_turn(Decoder::default(), |_, _| panic!("failed turn reused"));
    assert!(events.try_next().await.expect("start").is_some());
    assert!(matches!(
        events.next().await,
        Some(Err(ProviderError::StreamInterrupted { .. }))
    ));
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn cancelling_or_dropping_a_terminal_turn_discards_the_socket() {
    for drain in [false, true] {
        let (response, mut peer, cancel) = pair().await;
        let mut events =
            response.decode_turn(Decoder::default(), |_, _| panic!("abandoned turn reused"));
        peer.send(Message::text("start")).await.expect("start");
        peer.send(Message::text("stop")).await.expect("stop");
        assert!(events.try_next().await.expect("start").is_some());
        assert!(events.try_next().await.expect("stop").is_some());
        if drain {
            cancel.cancel();
            assert!(events.next().await.is_none());
        }
        drop(events);
        let closed = timeout(Duration::from_secs(5), peer.next())
            .await
            .expect("socket closed");
        assert!(!matches!(closed, Some(Ok(Message::Text(_)))));
    }
}
