//! The order in which a session applies its clients' commands (#1287).
use super::*;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};
use verona_core::{api::Engine, r#loop::LoopStop};
use verona_model::event::RawEvent;
use verona_protocol::wire;

const DEADLINE: Duration = Duration::from_secs(20);

/// A client on the JSON-RPC wire. Its server runs as its own task.
struct Client {
    input: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
}

fn request(id: &str, method: &str, params: impl Into<Value>) -> Value {
    let (method, params) = (format!("session/{method}"), params.into());
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn set_mode(id: &str, session: SessionId, mode: &str) -> Value {
    let control = json!({"kind":"permission_mode","mode":mode});
    let params = json!({"command_id":id,"session":session,"control":control});
    request(id, "set_control", params)
}

fn send(id: &str, session: SessionId, part: &Value) -> Value {
    let params = json!({"command_id":id,"session":session,"content":[part]});
    request(id, "send_message", params)
}

fn say(id: &str, session: SessionId) -> Value {
    send(id, session, &json!({"kind":"text","text":"Hello."}))
}

fn invoke(id: &str, session: SessionId, name: &str) -> Value {
    let params = json!({"command_id":id,"session":session,"name":name});
    request(id, "invoke_command", params)
}

fn interrupt(id: &str, session: SessionId) -> Value {
    request(id, "interrupt", json!({"command_id":id,"session":session}))
}

impl Client {
    async fn connect(engine: &Engine) -> Self {
        let (client, server) = tokio::io::duplex(1 << 16);
        let engine = engine.clone();
        tokio::spawn(async move {
            let (input, output) = tokio::io::split(server);
            wire::serve(&engine, input, output).await
        });
        let (output, input) = tokio::io::split(client);
        let mut client = Self {
            input,
            lines: BufReader::new(output).lines(),
        };
        let hello = json!({"jsonrpc":"2.0","id":"hello","method":"initialize","params":{"version":1,"capabilities":["pending_approvals"]}});
        client.send(&[hello]).await;
        client.accepted(&["hello"]).await;
        client
    }

    /// Starts a session, or attaches the one that this command started.
    async fn start(&mut self, id: &str) -> SessionId {
        self.send(&[request(id, "start_session", json!({"command_id":id}))])
            .await;
        let reply = self.replies(&[id]).await.remove(0);
        serde_json::from_value(reply["result"]["session"].clone()).expect("the new session")
    }

    /// Writes the frames at once, so that the server reads them together.
    async fn send(&mut self, frames: &[Value]) {
        let mut lines: Vec<_> = frames.iter().map(Value::to_string).collect();
        lines.push(String::new());
        let text = lines.join("\n");
        self.input.write_all(text.as_bytes()).await.expect("send");
    }

    /// Reads until each of these requests has its reply, in this order.
    async fn replies(&mut self, ids: &[&str]) -> Vec<Value> {
        let mut found = vec![Value::Null; ids.len()];
        while found.iter().any(Value::is_null) {
            let line = tokio::time::timeout(DEADLINE, self.lines.next_line())
                .await
                .expect("a reply arrives")
                .expect("read a frame")
                .expect("the server is open");
            let frame: Value = serde_json::from_str(&line).expect("a JSON frame");
            let frames = match frame {
                Value::Array(batch) => batch,
                frame => vec![frame],
            };
            for frame in frames {
                if let Some(at) = ids.iter().position(|id| frame["id"] == *id) {
                    found[at] = frame;
                }
            }
        }
        found
    }

    async fn accepted(&mut self, ids: &[&str]) {
        for reply in self.replies(ids).await {
            assert!(reply.get("error").is_none(), "{reply}");
        }
    }
}

/// A text file that downloads only once the test releases it.
struct Held {
    message: Value,
    requested: tokio::sync::oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl Held {
    /// A message that attaches the file.
    fn message(id: &str, session: SessionId) -> Self {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a port");
        let url = format!("http://{}/", listener.local_addr().expect("the port"));
        let (request, requested) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept the download");
            let mut lines = std::io::BufReader::new(&stream).lines();
            while lines
                .next()
                .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
            {}
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a test that has ended does not wait for the request"
            )]
            let _ = request.send(());
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a dropped sender and a wait that is over both release the download"
            )]
            let _ = released.recv_timeout(DEADLINE);
            let reply = "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 4\r\nconnection: close\r\n\r\nheld";
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a test that cancels the download has closed the connection"
            )]
            let _ = (&stream).write_all(reply.as_bytes());
        });
        Self {
            message: send(id, session, &json!({"kind":"attachment","reference":url})),
            requested,
            release,
        }
    }
}

/// The handle of the session that this command started.
async fn started(engine: &Engine, id: &str) -> SessionHandle {
    let start = Command::StartSession {
        cwd: None,
        controls: vec![],
    };
    engine.open(ClientCommand::new(id, start)).await.unwrap()
}

async fn journal(reader: &SessionReader) -> Vec<RawEvent> {
    reader
        .offload(|reader| reader.events(Seq::ZERO, reader.head()?))
        .await
        .expect("read the journal")
}

/// The commands that changed the session, in the order of their first event.
async fn recorded(reader: &SessionReader) -> Vec<String> {
    let mut commands = Vec::new();
    for event in journal(reader).await {
        if let Some(id) = event.unknown_fields.get("client_command_id") {
            let id = id.as_str().expect("a command id").to_owned();
            if !commands.contains(&id) {
                commands.push(id);
            }
        }
    }
    commands
}

/// Checks that each of the session's messages arrived in plan mode.
async fn assert_messages_in_plan_mode(reader: &SessionReader, messages: usize) {
    let mut received = journal(reader).await;
    received.retain(|event| event.kind.as_str() == "message.received");
    assert_eq!(received.len(), messages);
    let mut other_modes = Vec::new();
    for (at, event) in received.into_iter().enumerate() {
        let settings = reader
            .offload(move |reader| reader.settings_at(event.seq))
            .await
            .expect("read the settings");
        if settings.permission_mode() != verona_types::PermissionMode::Plan {
            other_modes.push(at);
        }
    }
    assert!(
        other_modes.is_empty(),
        "{} of {messages} messages arrived in another mode: {other_modes:?}",
        other_modes.len()
    );
}

/// A command that the project defines and that only starts on an idle session.
const CONTRACTED: (&str, &str) = (
    "contracted",
    "---\ndescription: Contracted\nresult_contract: {type: string}\n---\nReport.",
);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_with_plan_mode_always_starts_its_turn_in_plan_mode() {
    const ROUNDS: usize = 60;
    let f = Fixture::new();
    let turns = (0..ROUNDS).map(|_| Turn::new().text("done"));
    let engine = f.builder(Script::new().turns(turns)).build();
    let handle = engine.open(start()).await.unwrap();
    let mut client = Client::connect(&engine).await;
    let session = client.start("start/1").await;
    assert_eq!(session, handle.id());
    for round in 0..ROUNDS {
        let [reset, plan, message] = ["reset", "plan", "message"].map(|c| format!("{c}/{round}"));
        client.send(&[set_mode(&reset, session, "default")]).await;
        client.accepted(&[&reset]).await;
        let pair = [set_mode(&plan, session, "plan"), say(&message, session)];
        if round % 2 == 0 {
            client.send(&[json!(pair)]).await;
        } else {
            client.send(&pair).await;
        }
        client.accepted(&[&plan, &message]).await;
        handle.wait_idle().await.unwrap();
    }
    assert_messages_in_plan_mode(&handle.reader(), ROUNDS).await;
}

// The editor protocol submits its prompts this way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interruptible_prompt_sent_after_plan_mode_starts_its_turn_in_plan_mode() {
    const ROUNDS: usize = 40;
    let f = Fixture::new();
    let turns = (0..ROUNDS).map(|_| Turn::new().text("done"));
    let engine = f.builder(Script::new().turns(turns)).build();
    let handle = engine.open(start()).await.unwrap();
    let session = handle.id();
    for round in 0..ROUNDS {
        let mode = |name: &str, mode| {
            let control = Control::PermissionMode { mode };
            let command = Command::SetControl { session, control };
            handle.submit(ClientCommand::new(format!("{name}/{round}"), command))
        };
        mode("reset", PermissionMode::Default).await.unwrap();
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let parts = vec![InputPart::text("Hello.")];
        let (plan, prompt) = futures::join!(
            mode("plan", PermissionMode::Plan),
            handle.send_interruptible_prompt(parts, cancelled)
        );
        plan.unwrap();
        assert!(prompt.unwrap());
        handle.wait_idle().await.unwrap();
    }
    assert_messages_in_plan_mode(&handle.reader(), ROUNDS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_message_holds_back_only_the_later_commands_of_its_session() {
    let f = Fixture::new();
    let turns = (0..2).map(|_| Turn::new().text("done"));
    let engine = f.builder(Script::new().turns(turns)).build();
    let handle = engine.open(start()).await.unwrap();
    let mut client = Client::connect(&engine).await;
    let session = client.start("start/1").await;
    let other = client.start("start/2").await;
    let applied = set_mode("applied", session, "accept-edits");
    client.send(std::slice::from_ref(&applied)).await;
    client.accepted(&["applied"]).await;

    let slow = Held::message("slow", session);
    client
        .send(&[slow.message, set_mode("plan", session, "plan")])
        .await;
    slow.requested.await.unwrap();
    // A prompt that waits behind them can still be cancelled.
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let mut prompt =
        Box::pin(handle.send_interruptible_prompt(vec![InputPart::text("Hello.")], cancelled));
    assert!(futures::poll!(&mut prompt).is_pending());
    // Neither the other session nor a repeated command waits.
    let batch = json!([set_mode("other/1", other, "plan"), say("other/2", other)]);
    client.send(&[batch, applied]).await;
    client.accepted(&["other/1", "other/2", "applied"]).await;
    cancel.send_replace(true);
    assert!(!prompt.await.unwrap());
    let reader = handle.reader();
    assert_eq!(recorded(&reader).await, ["start/1", "applied"]);

    slow.release.send(()).unwrap();
    client.accepted(&["slow", "plan"]).await;
    let order = ["start/1", "applied", "slow", "plan"];
    assert_eq!(recorded(&reader).await, order);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_and_an_interrupt_pass_commands_that_wait_for_the_turn() {
    for passes in ["answer", "interrupt"] {
        let f = Fixture::new();
        let script = Script::new()
            .turn(Turn::new().tool_call("call-1", "change", json!({})))
            .turns((0..4).map(|_| Turn::new().text("done")));
        let engine = f
            .configured_builder(ScriptedProvider::new(script), true)
            .with_commands(commands::registry(&[CONTRACTED]))
            .interactive_approvals()
            .build();
        let handle = engine.open(start()).await.unwrap();
        let mut approvals = handle.approvals();
        let mut client = Client::connect(&engine).await;
        let session = client.start("start/1").await;
        client.send(&[say("first", session)]).await;
        client.accepted(&["first"]).await;
        let pending = approvals.wait_for(|pending| !pending.is_empty());
        let approval = tokio::time::timeout(DEADLINE, pending)
            .await
            .expect("the turn asks")
            .unwrap()[0]
            .id
            .to_string();
        let last = if passes == "answer" {
            let params = json!({"command_id":passes,"session":session,"approval":approval,
                "answer":{"kind":"deny"}});
            request(passes, "answer_approval", params)
        } else {
            interrupt(passes, session)
        };
        // The local command waits until the turn ends, and the message waits
        // behind it. The turn cannot end without the last command.
        let waiting = [
            invoke("command", session, "contracted"),
            say("message", session),
        ];
        client.send(&[json!([waiting[0], waiting[1], last])]).await;
        client.accepted(&["command", "message", passes]).await;
        let mut order = recorded(&handle.reader()).await;
        // The journal does not name the command that answered an approval.
        order.retain(|id| id != "interrupt");
        assert_eq!(order, ["start/1", "first", "command", "message"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_stops_the_turn_that_the_message_before_it_starts() {
    let f = Fixture::new();
    let turn = Turn::new().delay(DEADLINE * 2).text("too late");
    let engine = f.builder(Script::new().turn(turn)).build();
    let handle = engine.open(start()).await.unwrap();
    let mut client = Client::connect(&engine).await;
    let session = client.start("start/1").await;
    let slow = Held::message("slow", session);
    client
        .send(&[json!([slow.message, interrupt("stop", session)])])
        .await;
    slow.requested.await.unwrap();
    slow.release.send(()).unwrap();
    client.accepted(&["slow", "stop"]).await;
    let outcome = handle.wait_idle().await.unwrap().unwrap();
    assert_eq!(outcome.stop, LoopStop::Interrupted);

    // Nothing in front of this one starts a turn.
    let batch = json!([
        set_mode("plan", session, "plan"),
        interrupt("idle", session)
    ]);
    client.send(&[batch]).await;
    let replies = client.replies(&["plan", "idle"]).await;
    assert!(replies[0].get("error").is_none(), "{}", replies[0]);
    assert_eq!(replies[1]["error"]["message"], "the session is idle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_after_an_interrupt_is_received_after_it() {
    const ROUNDS: usize = 20;
    let f = Fixture::new();
    let turns = (0..2 * ROUNDS).map(|_| Turn::new().delay(DEADLINE * 2).text("too late"));
    let engine = f.builder(Script::new().turns(turns)).build();
    let mut client = Client::connect(&engine).await;
    for round in 0..ROUNDS {
        let session = client.start(&format!("start/{round}")).await;
        client.send(&[say("first", session)]).await;
        client.accepted(&["first"]).await;
        let batch = json!([interrupt("stop", session), say("next", session)]);
        client.send(&[batch]).await;
        client.accepted(&["stop", "next"]).await;
        let handle = started(&engine, &format!("start/{round}")).await;
        let order = recorded(&handle.reader()).await;
        assert_eq!(order[1..], ["first", "stop", "next"], "round {round}");
    }
    engine.suspend().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_that_an_interrupt_passes_starts_the_next_turn() {
    let f = Fixture::new();
    let script = Script::new()
        .turn(Turn::new().delay(DEADLINE * 2).text("too late"))
        .turn(Turn::new().text("done"));
    let engine = f.builder(script).build();
    let handle = engine.open(start()).await.unwrap();
    let mut client = Client::connect(&engine).await;
    let session = client.start("start/1").await;
    client.send(&[say("first", session)]).await;
    client.accepted(&["first"]).await;
    let slow = Held::message("slow", session);
    client
        .send(&[slow.message, interrupt("stop", session)])
        .await;
    slow.requested.await.unwrap();
    client.accepted(&["stop"]).await;
    let outcome = handle.wait_idle().await.unwrap().unwrap();
    assert_eq!(outcome.stop, LoopStop::Interrupted);
    slow.release.send(()).unwrap();
    client.accepted(&["slow"]).await;
    let outcome = handle.wait_idle().await.unwrap().unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let order = recorded(&handle.reader()).await;
    assert_eq!(order, ["start/1", "first", "stop", "slow"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_and_repeated_commands_leave_the_rest_of_the_batch_in_order() {
    const ROUNDS: usize = 20;
    let f = Fixture::new();
    // This one is rejected only when its turn comes.
    let broken = (
        "broken",
        "---\ndescription: Broken\ncapabilities: [absent]\nresult_contract: {type: string}\n---\nReport.",
    );
    let turns = (0..ROUNDS).map(|_| Turn::new().text("done"));
    let engine = f
        .builder(Script::new().turns(turns))
        .with_commands(commands::registry(&[broken]))
        .build();
    let mut client = Client::connect(&engine).await;
    let again = |mut request: Value, id: &str| {
        request["id"] = json!(id);
        request
    };
    for round in 0..ROUNDS {
        let start = format!("start/{round}");
        let session = client.start(&start).await;
        let handle = started(&engine, &start).await;
        let (plan, message) = (set_mode("plan", session, "plan"), say("message", session));
        let batch = json!([
            invoke("unknown", session, "unknown"),
            plan,
            again(plan.clone(), "plan/2"),
            invoke("broken", session, "broken"),
            message,
            again(message.clone(), "message/2"),
        ]);
        client.send(&[batch]).await;
        let applied = ["plan", "plan/2", "message", "message/2"];
        let rejected = ["unknown", "broken"];
        let replies = client
            .replies(&[applied.as_slice(), &rejected].concat())
            .await;
        for (at, reply) in replies.iter().enumerate() {
            let error = &reply["error"]["code"];
            let expected = (at >= applied.len()).then_some(-32003);
            assert_eq!(error, &json!(expected), "{reply}");
        }
        let reader = handle.reader();
        let order = recorded(&reader).await;
        assert_eq!(order[1..], ["plan", "message"], "round {round}");
        handle.wait_idle().await.unwrap();
        let head = reader.head().unwrap();
        client.send(&[json!([plan, message])]).await;
        client.accepted(&["plan", "message"]).await;
        assert_eq!(reader.head().unwrap(), head);
    }
}
