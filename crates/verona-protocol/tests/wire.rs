//! Framing, negotiation and transport contracts for JSON-RPC clients (#286).

#![cfg(test)]

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use verona_model::id::{IdGen, OperationId, Seq, SequentialIdGen, SessionId};
use verona_protocol::{
    command::ClientCommand,
    event::{Durable, DurableEvent, Ephemeral, EphemeralEvent, ErrorInfo, ErrorKind, Rejection},
    wire::{
        self, Approvals, FeedItem, Questions, Subscribe, Subscription, WireEngine, WireSession,
    },
};
use verona_types::time::Timestamp;

#[derive(Clone)]
struct Example;
#[async_trait]
impl WireEngine for Example {
    type Session = Self;
    fn interactive_approvals(&self) -> bool {
        false
    }
    async fn open(&self, _: ClientCommand) -> Result<Self, Rejection> {
        Ok(Self)
    }
    async fn subscribe(
        &self,
        request: Subscribe,
        _: bool,
    ) -> Result<Subscription<Self>, ErrorInfo> {
        let feed = if request.after.get() == 99 {
            stream::iter(["first", "another"])
                .map(|message| Err(ErrorInfo::new(ErrorKind::Storage, message)))
                .boxed()
        } else {
            stream::empty().boxed()
        };
        Ok(Subscription {
            active: Some(Self),
            feed,
        })
    }
}

#[async_trait]
impl WireSession for Example {
    fn id(&self) -> SessionId {
        SequentialIdGen::new().next_id()
    }
    fn questions(&self) -> Option<stream::BoxStream<'static, Questions>> {
        Some(
            stream::iter([Questions {
                session: self.id(),
                pending: vec![],
            }])
            .boxed(),
        )
    }
    async fn submit(&self, command: ClientCommand) -> Result<(), Rejection> {
        Err(Rejection::new(
            command.id,
            command.command.session(),
            ErrorInfo::new(ErrorKind::InvalidCommand, "fixture rejection"),
        ))
    }
}

struct Interactive {
    approvals: bool,
    questions: bool,
    writer: Option<Example>,
}

#[async_trait]
impl WireEngine for Interactive {
    type Session = Example;
    fn interactive_approvals(&self) -> bool {
        self.approvals
    }
    fn interactive_questions(&self) -> bool {
        self.questions
    }
    async fn open(&self, _: ClientCommand) -> Result<Self::Session, Rejection> {
        Ok(Example)
    }
    async fn subscribe(
        &self,
        request: Subscribe,
        _: bool,
    ) -> Result<Subscription<Example>, ErrorInfo> {
        let session = request.session;
        let durable = DurableEvent::new(
            session,
            Seq::new(1),
            SequentialIdGen::new().next_id(),
            Timestamp::from_millis(0),
            Durable::SessionResumed {},
        );
        let preview = EphemeralEvent::new(
            session,
            Ephemeral::Error {
                error: ErrorInfo::new(ErrorKind::Storage, "fixture"),
            },
        );
        let mut items = vec![
            FeedItem::Event(Box::new(durable.into())),
            FeedItem::PreviewGap,
            FeedItem::Event(Box::new(preview.into())),
        ];
        // Even a host that pushes snapshots on an unnegotiated feed must
        // not leak them to the client.
        items.push(FeedItem::Approvals(Approvals {
            session,
            pending: vec![],
        }));
        // A writer provides one snapshot via WireSession::questions.
        // Exercise the same gate on a custom feed without a writer.
        if self.writer.is_none() {
            items.push(FeedItem::Questions(Questions {
                session,
                pending: vec![],
            }));
        }
        Ok(Subscription {
            active: self.writer.clone(),
            feed: stream::iter(items).map(Ok).boxed(),
        })
    }
}

fn exported_schema() -> jsonschema::Validator {
    let schema = serde_json::from_str(include_str!("../bindings/protocol.schema.json")).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn request(id: impl Into<Value>, method: &str, params: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"method":method,"params":params.into()})
}

async fn frames(data: &[u8], chunk: usize) -> io::Result<Vec<Value>> {
    exchange(&Example, data, chunk).await
}

async fn exchange(host: &impl WireEngine, data: &[u8], chunk: usize) -> io::Result<Vec<Value>> {
    let (client, server) = tokio::io::duplex(512);
    let (mut input, mut output) = tokio::io::split(client);
    let (incoming, outgoing) = tokio::io::split(server);
    let mut received = Vec::new();
    let send = async {
        for bytes in data.chunks(chunk) {
            output.write_all(bytes).await?;
        }
        output.shutdown().await
    };
    tokio::try_join!(
        wire::serve(host, incoming, outgoing),
        send,
        input.read_to_end(&mut received)
    )?;
    Ok(received
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(serde_json::from_slice)
        .collect::<Result<Vec<_>, _>>()?)
}

#[tokio::test]
async fn answer_methods_require_both_peers_and_keep_the_advertised_order() {
    let schema = exported_schema();
    let session = Example.id();
    let operation: OperationId = SequentialIdGen::new().next_id();
    let support = [(false, false), (true, false), (false, true), (true, true)];
    for (approvals, questions) in support {
        let host = Interactive {
            approvals,
            questions,
            writer: Some(Example),
        };
        for (ask_approval, ask_question) in support {
            // Offer names out of order, including a duplicate and an unknown name.
            let mut offered = vec![
                "future",
                "attachment_paths",
                "live_previews",
                "live_previews",
            ];
            if ask_question {
                offered.push("structured_questions");
            }
            if ask_approval {
                offered.push("pending_approvals");
            }
            let batch = json!([
                request(1, "initialize", json!({"version":1,"capabilities":offered})),
                request(2, "session/start_session", json!({"command_id":"open"})),
                request(
                    3,
                    "session/answer_approval",
                    json!({"session":session,"command_id":"grant",
                    "approval":"one","answer":{"kind":"allow_once"}})
                ),
                request(
                    4,
                    "session/answer_question",
                    json!({"session":session,"command_id":"answer",
                    "operation":operation,"answer":{"kind":"option","number":1}})
                )
            ]);
            assert!(schema.is_valid(&batch), "{batch}");
            let shutdown = request(5, "session/shutdown", json!({"command_id":"local"}));
            let data = format!("{batch}\n{shutdown}\n");
            let frames = exchange(&host, data.as_bytes(), 512).await.unwrap();
            assert_eq!(frames.len(), 2);
            for frame in &frames {
                assert!(schema.is_valid(frame), "{frame}");
            }
            let replies = &frames[0];
            let can_approve = approvals && ask_approval;
            let can_answer = questions && ask_question;
            let mut caps = vec!["live_previews"];
            let mut methods = vec![
                "session/start_session",
                "session/resume_session",
                "session/send_message",
                "session/invoke_command",
                "session/set_control",
                "session/interrupt",
            ];
            if can_approve {
                caps.push("pending_approvals");
                methods.push("session/answer_approval");
            }
            caps.push("attachment_paths");
            if can_answer {
                caps.push("structured_questions");
                methods.push("session/answer_question");
            }
            assert_eq!(
                replies[0]["result"],
                json!({"version":1,"capabilities":caps,"commands":methods})
            );
            // A negotiated answer reaches the rejecting session. An unnegotiated
            // method is unknown to the connection.
            for (reply, negotiated) in [(&replies[2], can_approve), (&replies[3], can_answer)] {
                assert_eq!(
                    reply["error"]["code"],
                    if negotiated { -32003 } else { -32601 }
                );
            }
            assert_eq!(frames[1]["error"]["code"], -32601);
        }
    }
}

#[tokio::test]
async fn subscriptions_emit_only_negotiated_frames_in_the_exported_schema() {
    let schema = exported_schema();
    for writer in [Some(Example), None] {
        check_subscriptions(&schema, writer).await;
    }
}

async fn check_subscriptions(schema: &jsonschema::Validator, writer: Option<Example>) {
    use tokio::io::AsyncBufReadExt;
    let host = Interactive {
        approvals: true,
        questions: true,
        writer,
    };
    for offered in [
        vec!["unknown"],
        vec!["pending_approvals"],
        vec!["structured_questions"],
        vec!["live_previews"],
        vec!["pending_approvals", "structured_questions", "live_previews"],
    ] {
        let (client, server) = tokio::io::duplex(4096);
        let (incoming, outgoing) = tokio::io::split(server);
        let talk = async {
            let (read, mut write) = tokio::io::split(client);
            let mut lines = tokio::io::BufReader::new(read).lines();
            let init = request(1, "initialize", json!({"version":1,"capabilities":offered}));
            let sub = request(2, "session/subscribe", json!({"session":Example.id()}));
            write
                .write_all(format!("{init}\n{sub}\n").as_bytes())
                .await
                .unwrap();
            let mut seen = vec![];
            let mut deliveries = vec![];
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert!(schema.is_valid(&frame), "{frame}");
                if let Some(name) = frame["method"].as_str() {
                    if name == "session/subscription_closed" {
                        break;
                    }
                    if name == "session/event" {
                        deliveries.push(frame["params"]["delivery"].clone());
                    }
                    seen.push(name.to_owned());
                }
            }
            seen.sort();
            let mut expected = vec!["session/event"];
            if offered.contains(&"live_previews") {
                assert_eq!(deliveries, ["durable", "ephemeral"]);
                expected.push("session/event");
            } else {
                assert_eq!(deliveries, ["durable"]);
            }
            if offered.contains(&"pending_approvals") {
                expected.insert(0, "session/approvals");
            }
            if offered.contains(&"structured_questions") {
                expected.push("session/questions");
            }
            assert_eq!(seen, expected, "offered {offered:?}");
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(wire::serve(&host, incoming, outgoing), talk)
        })
        .await
        .expect("subscription closes");
        result.unwrap();
    }
}

#[tokio::test]
async fn batches_notifications_and_rejections_keep_their_ids_and_scopes() {
    let init = |id, v| {
        request(
            json!(id),
            "initialize",
            json!({"version":v,"capabilities":["pending_approvals","live_previews","future"]}),
        )
    };
    let session = Example.id();
    let batch = json!([
        init(1, 0),
        init(2, 1),
        {"jsonrpc":"2.0","method":"missing"},
        request(Value::Null, "missing", json!({})),
        request(json!(3), "session/answer_approval", json!({})),
        request(json!("a"), "session/start_session", json!({"command_id":"new"})),
        request(json!("b"), "session/interrupt", json!({"command_id":"stop","session":session})),
        request(json!(6), "session/send_message", json!({"command_id":4})),
        99,
        request(json!(7), "session/start_session", json!({"command_id":"rel","cwd":"rel"})),
        request(json!(8), "session/start_session", json!({"command_id":"abs","cwd":"/work"}))
    ]);
    let input = format!("{{bad\n[]\n{batch}\n[{{\"jsonrpc\":\"2.0\",\"method\":\"missing\"}}]\n");
    let result = frames(input.as_bytes(), 7).await.unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(result[0]["error"]["code"], -32700);
    assert_eq!(result[1]["error"]["code"], -32600);
    let replies = result[2].as_array().unwrap();
    assert_eq!(replies.len(), 10);
    assert_eq!(replies[0]["error"]["data"]["supported"], json!([1]));
    assert_eq!(
        replies[1]["result"]["capabilities"],
        json!(["live_previews"])
    );
    assert!(
        replies[1]["result"]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "session/invoke_command")
    );
    assert_eq!(replies[2]["id"], Value::Null);
    assert_eq!(replies[2]["error"]["code"], -32601);
    assert_eq!(replies[3]["error"]["code"], -32601);
    assert_eq!(replies[4]["result"]["session"], json!(session));
    assert_eq!(replies[5]["id"], "b");
    assert_eq!(replies[5]["error"]["data"]["command"], "stop");
    assert_eq!(replies[6]["error"]["code"], -32602);
    assert_eq!(replies[7]["error"]["code"], -32600);
    assert_eq!(replies[8]["id"], 7);
    assert_eq!(replies[8]["error"]["code"], -32602);
    assert_eq!(
        replies[8]["error"]["message"],
        r#""rel" is not an absolute path"#
    );
    assert_eq!(replies[9]["result"]["session"], json!(session));
}

#[tokio::test]
async fn attachment_paths_is_reported_to_a_client_that_offers_it() {
    let session = Example.id();
    for (offered, negotiated) in [
        (
            json!(["future", "attachment_paths"]),
            json!(["attachment_paths"]),
        ),
        (json!(["live_previews"]), json!(["live_previews"])),
    ] {
        let send = request(
            2,
            "session/send_message",
            json!({"command_id":"literal","session":session,
                "content":[{"kind":"attachment_path","path":"/w/notes#L12"}]}),
        );
        let init = request(1, "initialize", json!({"version":1,"capabilities":offered}));
        let replies = frames(format!("{init}\n{send}\n").as_bytes(), 64)
            .await
            .unwrap();
        let reply = |id| replies.iter().find(|r| r["id"] == id).unwrap();
        assert_eq!(reply(1)["result"]["capabilities"], negotiated);
        // The command decodes and reaches the engine, which rejects every command.
        assert_eq!(reply(2)["error"]["data"]["command"], "literal");
    }
}

#[tokio::test]
async fn malformed_text_and_oversized_unterminated_input_return_bounded_errors() {
    for (data, code) in [
        (vec![0xff, b'\n'], -32700),
        (vec![b'x'; wire::MAX_FRAME_LEN + 1], -32007),
    ] {
        let replies = frames(&data, 16 * 1024).await.unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["error"]["code"], code);
    }
}

proptest! {
    #[test]
    fn stream_chunk_boundaries_preserve_unicode_and_integer_request_ids(
        id in prop_oneof![any::<i64>().prop_map(|n|json!(n)), ".{0,96}".prop_map(|s|json!(s))],
        chunk in 1..128usize
    ) {
        let input = format!("{}\r\n",request(id.clone(),"initialize",json!({"version":1})));
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let result = runtime.block_on(frames(input.as_bytes(),chunk)).unwrap();
        prop_assert_eq!(result.len(),1);
        prop_assert_eq!(&result[0]["id"],&id);
        prop_assert_eq!(&result[0]["result"]["version"],&json!(wire::VERSION));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_socket_accepts_the_current_user_and_preserves_existing_paths() {
    use interprocess::local_socket::{
        GenericFilePath,
        tokio::{Stream, prelude::*},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wire.sock");
    std::fs::write(&path, b"existing file").unwrap();
    assert!(wire::LocalListener::bind(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"existing file");
    std::fs::remove_file(&path).unwrap();
    let listener = wire::LocalListener::bind(&path).unwrap();
    assert!(wire::LocalListener::bind(&path).is_err());
    let client = Stream::connect(path.as_path().to_fs_name::<GenericFilePath>().unwrap())
        .await
        .unwrap();
    let server = listener.accept().await.unwrap();
    let serve = wire::serve(&Example, &server, &server);
    let talk = async {
        use tokio::io::AsyncBufReadExt;
        let mut read = tokio::io::BufReader::new(&client);
        (&client).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"version\":1}}\n").await.unwrap();
        let mut line = String::new();
        read.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["result"]["version"],
            1
        );
        drop(read);
        drop(client);
    };
    let (result, ()) = tokio::join!(serve, talk);
    result.unwrap();
    drop(listener);
    assert!(!path.exists());
}

#[tokio::test]
async fn a_subscription_read_error_closes_that_feed_and_keeps_the_connection_available() {
    use tokio::io::AsyncBufReadExt;
    let schema = exported_schema();
    let (client, server) = tokio::io::duplex(1024);
    let (incoming, outgoing) = tokio::io::split(server);
    let host = wire::serve(&Example, incoming, outgoing);
    let talk = async {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(read).lines();
        let init = request(1, "initialize", json!({"version":1}));
        let follow = request(
            2,
            "session/subscribe",
            json!({"session":Example.id(),"after":99}),
        );
        write
            .write_all(format!("{init}\n{follow}\n").as_bytes())
            .await
            .unwrap();
        let mut frames = Vec::new();
        for _ in 0..4 {
            let line = lines.next_line().await.unwrap().unwrap();
            frames.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        for frame in &frames {
            assert!(schema.is_valid(frame), "{frame}");
        }
        assert_eq!(frames[2]["method"], "session/subscription_error");
        assert_eq!(frames[2]["params"]["error"]["message"], "first");
        assert_eq!(frames[3]["method"], "session/subscription_closed");
        let stop = request(3, "session/unsubscribe", json!({"session":Example.id()}));
        write
            .write_all(format!("{stop}\n").as_bytes())
            .await
            .unwrap();
        let result: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(result["id"], 3);
        assert!(schema.is_valid(&result), "{result}");
    };
    let (result, ()) = tokio::join!(host, talk);
    result.unwrap();
}

#[derive(Clone)]
struct Queued(std::sync::Arc<tokio::sync::Semaphore>);

#[async_trait]
impl WireEngine for Queued {
    type Session = Self;
    fn interactive_approvals(&self) -> bool {
        false
    }
    async fn open(&self, _: ClientCommand) -> Result<Self, Rejection> {
        Ok(self.clone())
    }
    async fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<Self>, ErrorInfo> {
        Ok(Subscription {
            active: Some(self.clone()),
            feed: Example.subscribe(request, approvals).await?.feed,
        })
    }
}

#[async_trait]
impl WireSession for Queued {
    fn id(&self) -> SessionId {
        Example.id()
    }
    async fn submit(&self, command: ClientCommand) -> Result<(), Rejection> {
        match command.command {
            verona_protocol::command::Command::Interrupt { .. } => self.0.add_permits(70),
            _ => self.0.acquire().await.expect("open gate").forget(),
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_batch_of_pending_requests_leaves_capacity_for_an_interrupt() {
    let engine = Queued(std::sync::Arc::new(tokio::sync::Semaphore::new(0)));
    let session = engine.id();
    let mut batch = vec![
        request("init", "initialize", json!({"version":1})),
        request(
            "open",
            "session/start_session",
            json!({"command_id":"open"}),
        ),
    ];
    for id in 0..70 {
        batch.push(request(
            id,
            "session/send_message",
            json!({"command_id":format!("m/{id}"),"session":session,"content":[]}),
        ));
    }
    batch.push(request(
        "release",
        "session/interrupt",
        json!({"session":session,"command_id":"release"}),
    ));
    let data = format!("{}\n", Value::Array(batch));
    let replies = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        exchange(&engine, data.as_bytes(), 128),
    )
    .await
    .expect("batch should settle")
    .unwrap();
    let batch = replies[0].as_array().unwrap();
    assert_eq!(batch.len(), 73);
    assert_eq!(batch.last().unwrap()["result"]["session"], json!(session));
    let rejected: Vec<_> = batch.iter().filter_map(|r| r.get("error")).collect();
    assert_eq!(rejected.len(), 6);
    assert!(
        rejected
            .iter()
            .all(|err| err["code"] == jsonrpsee::types::ErrorCode::ServerIsBusy.code())
    );
}

/// Opens a session only after the test adds a permit.
struct Gated(std::sync::Arc<tokio::sync::Semaphore>);

#[async_trait]
impl WireEngine for Gated {
    type Session = Example;
    fn interactive_approvals(&self) -> bool {
        false
    }
    async fn open(&self, _: ClientCommand) -> Result<Example, Rejection> {
        self.0.acquire().await.expect("open gate").forget();
        Ok(Example)
    }
    async fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<Example>, ErrorInfo> {
        Example.subscribe(request, approvals).await
    }
}

#[tokio::test]
async fn an_opening_session_holds_back_its_batch_and_not_other_frames() {
    use tokio::io::AsyncBufReadExt;
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let engine = Gated(std::sync::Arc::clone(&gate));
    let session = Example.id();
    let (client, server) = tokio::io::duplex(4096);
    let (incoming, outgoing) = tokio::io::split(server);
    let host = wire::serve(&engine, incoming, outgoing);
    let talk = async {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(read).lines();
        let init = request("init", "initialize", json!({"version":1}));
        let batch = json!([
            request(
                "open",
                "session/start_session",
                json!({"command_id":"open"})
            ),
            request(
                "after",
                "session/send_message",
                json!({"command_id":"after","session":session,"content":[]}),
            ),
        ]);
        let other = request("other", "session/unsubscribe", json!({"session":session}));
        write
            .write_all(format!("{init}\n{batch}\n{other}\n").as_bytes())
            .await
            .unwrap();
        let mut next = async || -> Value {
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        };
        assert_eq!(next().await["id"], "init");
        // The later frame is answered while the batch waits for its open.
        assert_eq!(next().await["id"], "other");
        gate.add_permits(1);
        let replies = next().await;
        assert_eq!(replies[0]["id"], "open");
        assert_eq!(replies[0]["result"]["session"], json!(session));
        // The writer, not the connection, rejected the message, so the request
        // after the open found the session it attached.
        assert_eq!(replies[1]["id"], "after");
        assert_eq!(replies[1]["error"]["message"], "fixture rejection");
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(host, talk)
    })
    .await
    .expect("the connection keeps serving while a session opens");
    result.unwrap();
}

/// Records the commands it receives. An open waits until the test adds a permit.
#[derive(Clone)]
struct Recording {
    gate: std::sync::Arc<tokio::sync::Semaphore>,
    submitted: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl WireEngine for Recording {
    type Session = Self;
    fn interactive_approvals(&self) -> bool {
        false
    }
    async fn open(&self, _: ClientCommand) -> Result<Self, Rejection> {
        self.gate.acquire().await.expect("open gate").forget();
        Ok(self.clone())
    }
    async fn subscribe(&self, _: Subscribe, _: bool) -> Result<Subscription<Self>, ErrorInfo> {
        Ok(Subscription {
            active: Some(self.clone()),
            feed: stream::pending().boxed(),
        })
    }
}

#[async_trait]
impl WireSession for Recording {
    fn id(&self) -> SessionId {
        Example.id()
    }
    async fn submit(&self, command: ClientCommand) -> Result<(), Rejection> {
        let mut submitted = self.submitted.lock().expect("the record");
        submitted.push(command.id.as_str().to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn a_command_is_submitted_in_order_even_if_its_batch_waits_for_an_open() {
    use tokio::io::AsyncBufReadExt;
    let engine = Recording {
        gate: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
        submitted: std::sync::Arc::default(),
    };
    let session = engine.id();
    let (client, server) = tokio::io::duplex(4096);
    let (incoming, outgoing) = tokio::io::split(server);
    let host = wire::serve(&engine, incoming, outgoing);
    let talk = async {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(read).lines();
        let command = |id: &str| {
            let params = json!({"command_id":id,"session":session,"content":[]});
            request(id, "session/send_message", params)
        };
        let start = json!({"command_id":"open"});
        let frames = [
            request("init", "initialize", json!({"version":1})),
            request("follow", "session/subscribe", json!({"session":session})),
            json!([
                command("first"),
                request("open", "session/start_session", start),
            ]),
            command("second"),
        ];
        for frame in frames {
            write
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut next = async || -> Value {
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        };
        for id in ["init", "follow", "second"] {
            assert_eq!(next().await["id"], id);
        }
        engine.gate.add_permits(1);
        let replies = next().await;
        assert_eq!(replies[0]["result"]["session"], json!(session));
        assert_eq!(replies[1]["result"]["session"], json!(session));
        assert_eq!(*engine.submitted.lock().unwrap(), ["first", "second"]);
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(host, talk)
    })
    .await
    .expect("every frame is answered");
    result.unwrap();
}

#[tokio::test]
async fn closing_the_input_still_answers_a_session_that_is_opening() {
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let engine = Gated(std::sync::Arc::clone(&gate));
    let (client, server) = tokio::io::duplex(4096);
    let (mut input, mut output) = tokio::io::split(client);
    let (incoming, outgoing) = tokio::io::split(server);
    let mut host = std::pin::pin!(wire::serve(&engine, incoming, outgoing));
    let frames = format!(
        "{}\n{}\n",
        request(1, "initialize", json!({"version":1})),
        request(2, "session/start_session", json!({"command_id":"open"})),
    );
    output.write_all(frames.as_bytes()).await.unwrap();
    output.shutdown().await.unwrap();
    let waiting = tokio::time::timeout(std::time::Duration::from_millis(100), &mut host).await;
    assert!(waiting.is_err(), "the server waits for the open");
    gate.add_permits(1);
    host.await.unwrap();
    let mut received = Vec::new();
    input.read_to_end(&mut received).await.unwrap();
    let replies: Vec<Value> = received
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(replies[1]["result"]["session"], json!(Example.id()));
}

/// Serves one session's feed from the test. Any other subscription, and each
/// open, is ready only after the test adds a permit.
struct Following {
    live: SessionId,
    feed: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<FeedItem>>>,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
}

impl Following {
    fn new() -> (
        Self,
        tokio::sync::mpsc::UnboundedSender<FeedItem>,
        std::sync::Arc<tokio::sync::Semaphore>,
    ) {
        let (send, feed) = tokio::sync::mpsc::unbounded_channel();
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let engine = Self {
            live: verona_model::id::SystemIdGen.next_id(),
            feed: std::sync::Mutex::new(Some(feed)),
            gate: std::sync::Arc::clone(&gate),
        };
        (engine, send, gate)
    }

    async fn wait(&self) {
        self.gate.acquire().await.expect("the gate").forget();
    }
}

#[async_trait]
impl WireEngine for Following {
    type Session = Example;
    fn interactive_approvals(&self) -> bool {
        false
    }
    async fn open(&self, _: ClientCommand) -> Result<Example, Rejection> {
        self.wait().await;
        Ok(Example)
    }
    async fn subscribe(
        &self,
        request: Subscribe,
        _: bool,
    ) -> Result<Subscription<Example>, ErrorInfo> {
        let feed = if request.session == self.live {
            self.feed.lock().expect("the feed").take()
        } else {
            self.wait().await;
            None
        };
        Ok(Subscription {
            active: Some(Example),
            feed: stream::unfold(feed, |mut feed| async move {
                let item = feed.as_mut()?.recv().await?;
                Some((Ok(item), feed))
            })
            .boxed(),
        })
    }
}

#[tokio::test]
async fn a_subscribe_holds_back_later_requests_and_not_other_feeds() {
    use tokio::io::AsyncBufReadExt;
    let (engine, feed, gate) = Following::new();
    let (live, session) = (engine.live, Example.id());
    let (client, server) = tokio::io::duplex(4096);
    let (incoming, outgoing) = tokio::io::split(server);
    let host = wire::serve(&engine, incoming, outgoing);
    let talk = async {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(read).lines();
        let mut next = async || -> Value {
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        };
        let frames = [
            request("init", "initialize", json!({"version":1})),
            request("live", "session/subscribe", json!({"session":live})),
            request("follow", "session/subscribe", json!({"session":session})),
            request(
                "after",
                "session/send_message",
                json!({"command_id":"after","session":session,"content":[]}),
            ),
        ];
        for frame in frames {
            write
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        assert_eq!(next().await["id"], "init");
        assert_eq!(next().await["id"], "live");
        // The first session's feed goes on while the second subscription waits.
        let event = DurableEvent::new(
            live,
            Seq::new(1),
            SequentialIdGen::new().next_id(),
            Timestamp::from_millis(0),
            Durable::SessionResumed {},
        );
        feed.send(FeedItem::Event(Box::new(event.into()))).unwrap();
        assert_eq!(next().await["method"], "session/event");
        gate.add_permits(1);
        assert_eq!(next().await["result"]["session"], json!(session));
        // The writer, not the connection, rejected the message, so the later
        // frame found the session that the subscription attached.
        let (mut reply, mut closed) = (next().await, next().await);
        if reply["id"] != "after" {
            std::mem::swap(&mut reply, &mut closed);
        }
        assert_eq!(reply["error"]["message"], "fixture rejection");
        assert_eq!(closed["method"], "session/subscription_closed");
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(host, talk)
    })
    .await
    .expect("the connection keeps serving while a subscription waits");
    result.unwrap();
}

#[tokio::test]
async fn closing_the_input_still_answers_a_batch_that_waits_for_a_subscription() {
    let (engine, _feed, gate) = Following::new();
    let session = Example.id();
    let (client, server) = tokio::io::duplex(4096);
    let (mut input, mut output) = tokio::io::split(client);
    let (incoming, outgoing) = tokio::io::split(server);
    let mut host = std::pin::pin!(wire::serve(&engine, incoming, outgoing));
    let batch = json!([
        request("init", "initialize", json!({"version":1})),
        request(
            "open",
            "session/start_session",
            json!({"command_id":"open"})
        ),
        request("follow", "session/subscribe", json!({"session":session})),
        request("stop", "session/unsubscribe", json!({"session":session})),
    ]);
    output
        .write_all(format!("{batch}\n").as_bytes())
        .await
        .unwrap();
    output.shutdown().await.unwrap();
    // The input ends while the session opens. Its subscription starts later.
    for step in ["the open", "the subscription"] {
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(100), &mut host).await;
        assert!(waiting.is_err(), "the server waits for {step}");
        gate.add_permits(1);
    }
    host.await.unwrap();
    let mut received = Vec::new();
    input.read_to_end(&mut received).await.unwrap();
    let replies: Vec<Value> = serde_json::from_slice(&received).unwrap();
    let ids: Vec<_> = replies.iter().map(|reply| &reply["id"]).collect();
    assert_eq!(ids, ["init", "open", "follow", "stop"]);
    assert!(replies.iter().all(|reply| reply.get("result").is_some()));
}
