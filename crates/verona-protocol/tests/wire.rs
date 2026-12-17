//! Framing, negotiation and transport contracts for JSON-RPC clients (#286).

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use verona_model::id::{IdGen, SequentialIdGen, SessionId};
use verona_protocol::{
    command::ClientCommand,
    event::{ErrorInfo, ErrorKind, Rejection},
    wire::{self, Subscribe, Subscription, WireEngine, WireSession},
};

#[derive(Clone)]
struct Example;
impl WireEngine for Example {
    type Session = Self;
    fn interactive_approvals(&self) -> bool {
        false
    }
    fn open(&self, _: ClientCommand) -> Result<Self, Rejection> {
        Ok(Self)
    }
    fn subscribe(&self, request: Subscribe, _: bool) -> Result<Subscription<Self>, ErrorInfo> {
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
    async fn submit(&self, cmd: ClientCommand) -> Result<(), Rejection> {
        Err(Rejection::new(
            cmd.id,
            cmd.command.session(),
            ErrorInfo::new(ErrorKind::InvalidCommand, "fixture rejection"),
        ))
    }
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
        99
    ]);
    let input = format!("{{bad\n[]\n{batch}\n[{{\"jsonrpc\":\"2.0\",\"method\":\"missing\"}}]\n");
    let result = frames(input.as_bytes(), 7).await.unwrap();
    assert_eq!(result.len(), 3);
    assert_eq!(result[0]["error"]["code"], -32700);
    assert_eq!(result[1]["error"]["code"], -32600);
    let replies = result[2].as_array().unwrap();
    assert_eq!(replies.len(), 8);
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
    };
    let (result, ()) = tokio::join!(host, talk);
    result.unwrap();
}

#[derive(Clone)]
struct Queued(std::sync::Arc<tokio::sync::Semaphore>);

impl WireEngine for Queued {
    type Session = Self;
    fn interactive_approvals(&self) -> bool {
        false
    }
    fn open(&self, _: ClientCommand) -> Result<Self, Rejection> {
        Ok(self.clone())
    }
    fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<Self>, ErrorInfo> {
        Ok(Subscription {
            active: Some(self.clone()),
            feed: Example.subscribe(request, approvals)?.feed,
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
