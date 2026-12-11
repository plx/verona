//! Real process pipes, shutdown, read-only replay and Unix clients (#295).
use super::{Fixture, Mock, MockServer, ResponseTemplate, method, response};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(20);

struct Client<R, W> {
    input: W,
    lines: Lines<R>,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Client<R, W> {
    async fn send(&mut self, id: u32, method: &str, params: Value) {
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.input
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write request frame");
    }

    async fn until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        timeout(DEADLINE, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .expect("read server stdout")
                    .expect("server closed");
                let json: Value =
                    serde_json::from_str(&line).expect("stdout is exclusively JSON-RPC");
                assert!(json.get("error").is_none(), "{json}");
                if predicate(&json) {
                    return json;
                }
            }
        })
        .await
        .expect("server response deadline")
    }

    async fn initialize(&mut self) {
        self.send(
            1,
            "initialize",
            json!({"version":1,"capabilities":["pending_approvals","live_previews"]}),
        )
        .await;
        let hello = self.until(|n| n["id"] == 1).await;
        assert_eq!(
            hello["result"]["capabilities"],
            json!(["live_previews", "pending_approvals"])
        );
    }

    async fn prompt(&mut self) -> Value {
        self.initialize().await;
        self.send(2, "session/start_session", json!({"command_id":"start"}))
            .await;
        let session = self.until(|n| n["id"] == 2).await["result"]["session"].clone();
        assert!(session.is_string());
        self.send(3, "session/subscribe", json!({"session":session}))
            .await;
        self.until(|n| n["id"] == 3).await;
        self.send(4, "session/send_message", json!({"command_id":"ask","session":session,"content":[{"kind":"text","text":"Greet me."}]})).await;
        session
    }
}

fn stdio(
    fixture: &Fixture,
    url: &str,
    credentials: bool,
) -> (Child, Client<BufReader<ChildStdout>, ChildStdin>) {
    let mut command = fixture.subcommand(url, "serve");
    if !credentials {
        command.env_remove("ANTHROPIC_API_KEY");
    }
    let mut child = command.spawn().expect("start verona serve");
    let client = Client {
        input: child.stdin.take().expect("piped stdin"),
        lines: BufReader::new(child.stdout.take().expect("piped stdout")).lines(),
    };
    (child, client)
}

#[tokio::test]
async fn stdio_runs_a_prompt_and_replays_the_recorded_result_without_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    let session = client.prompt().await;
    let receipt = client.until(|n| n["params"]["command"] == "ask").await;
    let finished = |n: &Value| n["params"]["event"]["type"] == "invocation_finished";
    let final_event = client.until(finished).await;
    assert!(
        final_event["params"]["event"]["output"]
            .to_string()
            .contains("Hello.")
    );
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let (mut offline, mut replay) = stdio(&fixture, &server.uri(), false);
    replay.initialize().await;
    replay
        .send(
            2,
            "session/subscribe",
            json!({"session":session,"after":receipt["params"]["seq"]}),
        )
        .await;
    assert_eq!(replay.until(finished).await, final_event);
    replay
        .until(|n| n["method"] == "session/subscription_closed")
        .await;
    drop(replay);
    assert!(
        timeout(DEADLINE, offline.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
async fn delayed_provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(60))
                .set_body_raw(response(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    server
}

#[cfg(unix)]
fn signal(child: &Child, name: &str) {
    assert!(
        std::process::Command::new("kill")
            .arg(name)
            .arg(child.id().expect("live server process ID").to_string())
            .status()
            .expect("send signal to server process")
            .success()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sigint_with_an_open_stdin_pipe_settles_an_active_turn_before_exit() {
    let server = delayed_provider().await;
    let fixture = Fixture::new();
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    let session = client.prompt().await;
    client
        .until(|n| n["params"]["event"]["type"] == "invocation_started")
        .await;
    signal(&child, "-INT");
    assert_eq!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .code(),
        Some(130)
    );
    drop(client);

    let (mut offline, mut replay) = stdio(&fixture, &server.uri(), false);
    replay.initialize().await;
    replay
        .send(2, "session/subscribe", json!({"session":session}))
        .await;
    let event = replay
        .until(|n| n["params"]["event"]["type"] == "invocation_finished")
        .await;
    assert_eq!(event["params"]["event"]["outcome"]["kind"], "interrupted");
    drop(replay);
    assert!(
        timeout(DEADLINE, offline.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn socket_accepts_separate_clients_and_releases_the_name_on_termination() {
    use tokio::net::UnixStream;
    let server = delayed_provider().await;
    let fixture = Fixture::new();
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("verona.sock");
    let mut child = fixture
        .subcommand(&server.uri(), "serve")
        .arg("--socket")
        .arg(&path)
        .spawn()
        .unwrap();
    let connect = || async {
        let stream = timeout(DEADLINE, async {
            loop {
                match UnixStream::connect(&path).await {
                    Ok(stream) => break stream,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => panic!("connect: {err}"),
                }
            }
        })
        .await
        .unwrap();
        let (read, input) = stream.into_split();
        Client {
            input,
            lines: BufReader::new(read).lines(),
        }
    };
    let mut first = connect().await;
    let session = first.prompt().await;
    first
        .until(|frame| frame["params"]["event"]["type"] == "invocation_started")
        .await;
    let mut second = connect().await;
    second.initialize().await;
    drop(first);
    second
        .send(2, "session/subscribe", json!({"session":session}))
        .await;
    second.until(|frame| frame["id"] == 2).await;
    second
        .send(
            3,
            "session/interrupt",
            json!({"session":session,"command_id":"reconnected-interrupt"}),
        )
        .await;
    let finished = second
        .until(|frame| frame["params"]["event"]["type"] == "invocation_finished")
        .await;
    assert_eq!(
        finished["params"]["event"]["outcome"]["kind"],
        "interrupted"
    );
    signal(&child, "-TERM");
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!path.try_exists().unwrap());
    timeout(DEADLINE, async {
        while second.lines.next_line().await.unwrap().is_some() {}
    })
    .await
    .expect("server closes remaining clients");
}
