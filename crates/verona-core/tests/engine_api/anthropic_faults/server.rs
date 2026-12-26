//! A Messages server on loopback that follows a script. Owned by #537.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use verona_core::session::SessionEnv;
use verona_model::id::{Seq, SessionId};

use super::case::{Cut, End, Frame, Reply, Split, Spot, answer};

/// One request, and what the server did with it.
#[derive(Debug, Clone)]
pub(super) struct Exchange {
    /// The request line and the headers.
    pub(super) head: String,
    pub(super) body: String,
    /// How much of the journal was written when the request arrived.
    pub(super) journal: Seq,
    /// `None` for a request that the script doesn't have.
    pub(super) reply: Option<Reply>,
    /// How many bytes of the answer the server wrote.
    pub(super) sent: usize,
    /// The server is waiting for [`Server::release`].
    pub(super) holding: bool,
    /// The client closed the connection during that wait.
    pub(super) closed: bool,
    done: bool,
}

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    exchanges: Vec<Exchange>,
    /// Connections that closed before a whole request arrived.
    incomplete: usize,
}

#[derive(Clone)]
pub(super) struct Server {
    script: Arc<Mutex<Script>>,
    gate: Arc<Notify>,
}

impl Server {
    /// Starts the server, and returns it with its base URL.
    pub(super) async fn start(
        replies: Vec<Reply>,
        env: SessionEnv,
        session: SessionId,
    ) -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let server = Self {
            script: Arc::new(Mutex::new(Script {
                replies: replies.into(),
                ..Script::default()
            })),
            gate: Arc::default(),
        };
        let accepting = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let head = {
                    let env = env.clone();
                    move || env.journal.head(&session).expect("read the journal's head")
                };
                tokio::spawn(accepting.clone().exchange(stream, head));
            }
        });
        (server, url)
    }

    fn script(&self) -> MutexGuard<'_, Script> {
        self.script.lock().expect("no task panicked")
    }

    pub(super) fn exchanges(&self) -> Vec<Exchange> {
        self.script().exchanges.clone()
    }

    /// Whether the latest request satisfies `test`.
    pub(super) fn last(&self, test: impl FnOnce(&Exchange) -> bool) -> bool {
        self.script().exchanges.last().is_some_and(test)
    }

    /// Whether the server has nothing left to do for the requests it got.
    pub(super) fn is_idle(&self) -> bool {
        self.script().exchanges.iter().all(|exchange| exchange.done)
    }

    /// Lets the server send the rest of an answer that it holds back.
    pub(super) fn release(&self) {
        self.gate.notify_one();
    }

    /// Checks that each connection carried one whole request, and that these
    /// were as many as the script has.
    pub(super) fn check_script(&self) {
        let script = self.script();
        assert_eq!(script.incomplete, 0, "a connection sent no whole request");
        for (n, exchange) in (1..).zip(&script.exchanges) {
            assert!(
                exchange.reply.is_some(),
                "request {n} was not planned: {exchange:?}"
            );
        }
        assert!(
            script.replies.is_empty(),
            "never asked for {:?}",
            script.replies
        );
    }

    async fn exchange(self, mut stream: TcpStream, journal: impl Fn() -> Seq) {
        let Some((head, body)) = read_request(&mut stream).await else {
            self.script().incomplete += 1;
            return;
        };
        let journal = journal();
        let (n, reply) = {
            let mut script = self.script();
            let reply = script.replies.pop_front();
            script.exchanges.push(Exchange {
                head,
                body,
                journal,
                reply,
                sent: 0,
                holding: false,
                closed: false,
                done: false,
            });
            (script.exchanges.len(), reply)
        };
        match reply {
            None => status(&mut stream, n, 400, None).await,
            Some(Reply::NoResponse) => {}
            Some(Reply::Status(code, wait)) => status(&mut stream, n, code, wait).await,
            Some(Reply::Answer {
                call,
                split,
                hold,
                cut,
            }) => {
                let frames = answer(n, call);
                let end = cut.map_or(End::Clean, |cut| cut.end);
                let first = self.answer(&mut stream, n, &frames, split, hold, cut).await;
                self.write(&mut stream, n, &last_bytes(end), first).await;
            }
        }
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the client may have closed the connection already"
        )]
        let _ = stream.shutdown().await;
        self.script().exchanges[n - 1].done = true;
    }

    /// Sends the headers and the body up to its cut, in chunks. Returns how
    /// much of the body that is.
    async fn answer(
        &self,
        stream: &mut TcpStream,
        n: usize,
        frames: &[Frame],
        split: Split,
        hold: Option<Spot>,
        cut: Option<Cut>,
    ) -> usize {
        let body: String = frames.iter().map(|frame| &*frame.bytes).collect();
        let end = cut.map_or(body.len(), |cut| cut.at.offset(frames));
        let pause = match hold {
            Some(Spot::Body(at)) => Some(at.offset(frames)),
            Some(Spot::Headers) | None => None,
        };
        if matches!(hold, Some(Spot::Headers)) {
            self.hold(stream, n).await;
        }
        let mut wire = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nrequest-id: req_{n}\r\n\
             transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
        )
        .into_bytes();
        let mut start = 0;
        let ends = chunk_ends(frames, split);
        for stop in ends
            .into_iter()
            .chain(pause)
            .chain([end])
            .collect::<BTreeSet<_>>()
        {
            if stop > start && stop <= end {
                wire.extend(chunk(&body.as_bytes()[start..stop]));
                start = stop;
            }
            if pause == Some(stop) {
                self.write(stream, n, &wire, start).await;
                wire.clear();
                self.hold(stream, n).await;
            }
        }
        self.write(stream, n, &wire, start).await;
        end
    }

    /// Writes part of an answer. A client that gave up may have closed the
    /// connection, so an error only means that nothing more was sent.
    async fn write(&self, stream: &mut TcpStream, n: usize, bytes: &[u8], sent: usize) {
        if stream.write_all(bytes).await.is_ok() {
            self.script().exchanges[n - 1].sent = sent;
        }
    }

    /// Waits for [`Self::release`], and notices if the client closes first.
    async fn hold(&self, stream: &mut TcpStream, n: usize) {
        self.script().exchanges[n - 1].holding = true;
        let mut byte = [0];
        tokio::select! {
            () = self.gate.notified() => {}
            // The client sends nothing more, so this is an end or an error.
            _ = stream.read(&mut byte) => {
                self.script().exchanges[n - 1].closed = true;
                self.gate.notified().await;
            }
        }
        self.script().exchanges[n - 1].holding = false;
    }
}

/// Where the chunks of a whole answer end, as offsets in its body.
pub(super) fn chunk_ends(frames: &[Frame], split: Split) -> Vec<usize> {
    let mut length = 0;
    let frames: Vec<usize> = frames
        .iter()
        .map(|frame| {
            length += frame.bytes.len();
            length
        })
        .collect();
    match split {
        Split::Frames => frames,
        Split::Every(bytes) => (bytes..length).step_by(bytes).collect(),
    }
}

/// One chunk of an HTTP body. hyper gives the client each chunk separately,
/// also when several arrive together.
fn chunk(bytes: &[u8]) -> Vec<u8> {
    [format!("{:x}\r\n", bytes.len()).as_bytes(), bytes, b"\r\n"].concat()
}

fn last_bytes(end: End) -> Vec<u8> {
    let error = b"event: error\n\
        data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n";
    match end {
        End::Dropped => Vec::new(),
        End::Clean => b"0\r\n\r\n".to_vec(),
        End::ErrorEvent => [&chunk(error)[..], b"0\r\n\r\n"].concat(),
    }
}

async fn status(stream: &mut TcpStream, n: usize, code: u16, wait: Option<u64>) {
    let kind = match code {
        400 => "invalid_request_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    };
    let body = format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"refused"}}}}"#);
    let hint = wait.map_or(String::new(), |ms| format!("retry-after-ms: {ms}\r\n"));
    let response = format!(
        "HTTP/1.1 {code} Refused\r\ncontent-type: application/json\r\nrequest-id: req_{n}\r\n\
         {hint}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a client that misses this answer fails the checks of the case"
    )]
    let _ = stream.write_all(response.as_bytes()).await;
}

/// Reads one request with a `content-length`. `None` if the connection ends
/// first.
async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut bytes = Vec::new();
    let head = loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let body = bytes.split_off(end + 4);
            break String::from_utf8(std::mem::replace(&mut bytes, body)).ok()?;
        }
        read_more(stream, &mut bytes).await?;
    };
    let length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())?
    })?;
    while bytes.len() < length {
        read_more(stream, &mut bytes).await?;
    }
    Some((head, String::from_utf8(bytes).ok()?))
}

async fn read_more(stream: &mut TcpStream, bytes: &mut Vec<u8>) -> Option<()> {
    let read = stream.read_buf(bytes).await.ok()?;
    (read > 0).then_some(())
}
