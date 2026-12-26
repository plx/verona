//! Framing, request IDs and cancellation for the stdio client (#148).

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_lsp::ResponseError;
use lsp_types::request::Request;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::client::{ClientError, CloseReason};

const MAX_HEADERS_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

// Reading a line reports text that is not UTF-8 as invalid data, and reading a
// body reports a stream that ends inside it as an unexpected end.
fn read_failure(error: io::Error) -> CloseReason {
    match error.kind() {
        ErrorKind::InvalidData => CloseReason::Protocol("LSP header is not UTF-8"),
        ErrorKind::UnexpectedEof => CloseReason::OutputClosed,
        _ => CloseReason::Read(error),
    }
}

pub(super) async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<Value, CloseReason> {
    let invalid = CloseReason::Protocol;
    let mut remaining = MAX_HEADERS_BYTES;
    let mut length = None;
    loop {
        let mut line = String::new();
        let n = (&mut *reader)
            .take(remaining as u64)
            .read_line(&mut line)
            .await
            .map_err(read_failure)?;
        remaining -= n;
        // A line stops early only at the size limit or where the output ends.
        if remaining > 0 && !line.ends_with('\n') {
            return Err(CloseReason::OutputClosed);
        }
        if remaining == 0 || !line.ends_with("\r\n") {
            return Err(invalid("invalid or oversized LSP frame header"));
        }
        if line == "\r\n" {
            break;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("malformed LSP header"))?;
        if key.eq_ignore_ascii_case("Content-Length") {
            #[expect(
                clippy::map_err_ignore,
                reason = "the parser's error says only that the value is not a length, as the reason does"
            )]
            let size = value
                .trim()
                .parse::<usize>()
                .map_err(|_| invalid("invalid Content-Length"))?;
            if size > MAX_BODY_BYTES || length.replace(size).is_some() {
                return Err(invalid("oversized or duplicate Content-Length"));
            }
        }
    }
    let mut bytes = vec![0; length.ok_or_else(|| invalid("missing Content-Length"))?];
    reader.read_exact(&mut bytes).await.map_err(read_failure)?;
    let message: Value = serde_json::from_slice(&bytes)?;
    if message["jsonrpc"] != "2.0" {
        return Err(invalid("invalid JSON-RPC version"));
    }
    Ok(message)
}

pub(super) async fn write_frames(
    mut writer: impl AsyncWrite + Unpin,
    outgoing: &mut mpsc::Receiver<Value>,
) -> io::Result<()> {
    while let Some(value) = outgoing.recv().await {
        let bytes = serde_json::to_vec(&value)?;
        writer
            .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
            .await?;
        writer.write_all(&bytes).await?;
        writer.flush().await?;
    }
    writer.shutdown().await
}

type Replies = HashMap<i32, oneshot::Sender<Result<Value, ClientError>>>;

#[derive(Debug, Default)]
struct Requests {
    next_id: i32,
    replies: Replies,
}

fn method_message(method: &str, params: Value) -> Value {
    let mut message = json!({"jsonrpc":"2.0","method":method});
    if !params.is_null() {
        message["params"] = params;
    }
    message
}

#[derive(Debug)]
pub(super) struct Connection {
    outgoing: mpsc::Sender<Value>,
    pending: Mutex<Option<Requests>>,
    // Set before `pending` is emptied or the queue closes.
    reason: OnceLock<Arc<CloseReason>>,
}

impl Connection {
    pub(super) fn new() -> (Arc<Self>, mpsc::Receiver<Value>) {
        let (outgoing, reader) = mpsc::channel(256);
        (
            Arc::new(Self {
                outgoing,
                pending: Mutex::new(Some(Requests::default())),
                reason: OnceLock::new(),
            }),
            reader,
        )
    }

    /// End the connection and its pending requests. The first reason is kept.
    pub(super) fn close(&self, reason: CloseReason) {
        self.reason.get_or_init(|| Arc::new(reason));
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    pub(super) fn is_closed(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    /// The error for a call that the closed connection fails.
    pub(super) fn closed(&self) -> ClientError {
        ClientError::Closed(self.reason.get().cloned())
    }

    fn check_open(&self) -> Result<(), ClientError> {
        if self.is_closed() {
            return Err(self.closed());
        }
        Ok(())
    }

    fn unsent<T>(&self, error: &mpsc::error::TrySendError<T>) -> ClientError {
        match error {
            mpsc::error::TrySendError::Full(_) => ClientError::Busy,
            mpsc::error::TrySendError::Closed(_) => self.closed(),
        }
    }

    pub(super) async fn writable(&self) -> Result<(), ClientError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "a closed channel's error says only that, and `closed` gives the reason that the connection recorded"
        )]
        let permit = self.outgoing.reserve().await.map_err(|_| self.closed())?;
        drop(permit);
        Ok(())
    }

    fn send(&self, value: Value) -> Result<(), ClientError> {
        self.outgoing
            .try_send(value)
            .map_err(|error| self.unsent(&error))
    }

    pub(super) fn notify(&self, method: &str, params: Value) -> Result<(), ClientError> {
        self.check_open()?;
        self.send(method_message(method, params))
    }

    pub(super) async fn reply(&self, value: Value) -> Result<(), CloseReason> {
        #[expect(
            clippy::map_err_ignore,
            reason = "the queue closes after a failed write, whose own error is already recorded and stays the reason"
        )]
        self.outgoing
            .send(value)
            .await
            .map_err(|_| CloseReason::Write(ErrorKind::BrokenPipe.into()))
    }

    pub(super) fn deliver(&self, message: &Value) -> Result<(), CloseReason> {
        let id = message["id"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .ok_or(CloseReason::Protocol("invalid response id"))?;
        let result = match (message.get("error"), message.get("result")) {
            // A reply that is wrong fails its request and no other.
            (Some(error), None) => Err(ResponseError::deserialize(error)
                .map_or_else(ClientError::Json, ClientError::Response)),
            (None, Some(result)) => Ok(result.clone()),
            _ => Err(ClientError::Protocol("invalid response payload")),
        };
        if let Some(tx) = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|p| p.replies.remove(&id))
        {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when nobody waits for the answer any more"
            )]
            let _ = tx.send(result);
        }
        Ok(())
    }

    pub(super) async fn request<R: Request>(
        &self,
        params: R::Params,
        limit: Duration,
    ) -> Result<R::Result, ClientError> {
        self.check_open()?;
        let mut message = method_message(R::METHOD, serde_json::to_value(params)?);
        let (tx, rx) = oneshot::channel();
        let cancel = self
            .outgoing
            .clone()
            .try_reserve_owned()
            .map_err(|error| self.unsent(&error))?;
        let id = {
            let mut lock = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let pending = lock.as_mut().ok_or_else(|| self.closed())?;
            // Keep room for server-to-client replies even with stalled requests.
            if pending.replies.len() >= 128 {
                return Err(ClientError::Busy);
            }
            let id = pending.next_id;
            pending.next_id = id
                .checked_add(1)
                .ok_or(ClientError::Protocol("request ID space exhausted"))?;
            pending.replies.insert(id, tx);
            id
        };
        let mut guard = Pending {
            connection: self,
            id,
            cancel: None,
        };
        message["id"] = json!(id);
        self.send(message)?;
        guard.cancel = Some(cancel);
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, and a closed channel's only that, while `closed` gives the reason that the connection recorded"
        )]
        let response = timeout(limit, rx)
            .await
            .map_err(|_| ClientError::Timeout(R::METHOD))?
            .map_err(|_| self.closed())??;
        Ok(serde_json::from_value(response)?)
    }
}

// Dropping a request future cancels exactly its ID, including on timeout.
// Late responses have no waiter. A response that already won the race removed
// its entry and therefore never receives a redundant cancel notification.
struct Pending<'a> {
    connection: &'a Connection,
    id: i32,
    cancel: Option<mpsc::OwnedPermit<Value>>,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let still_pending = self
            .connection
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|p| p.replies.remove(&self.id))
            .is_some();
        if still_pending && let Some(permit) = self.cancel.take() {
            permit.send(method_message("$/cancelRequest", json!({"id":self.id})));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, BufReader, ReadBuf, duplex};

    #[tokio::test]
    async fn invalid_frames_fail_before_allocating_a_body() {
        for input in [
            "Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}",
            "Content-Length: 123456789\r\n\r\n",
            "Content-Length: -1\r\n\r\n",
            "Content-Length: 2\n\n{}",
            "Content-Type: application/vscode-jsonrpc\r\n\r\n",
            "Content-Length: 4\r\n\r\n{}",
            "Content-Length: 2\r\n\r\n{}",
        ] {
            assert!(
                read_frame(&mut input.as_bytes()).await.is_err(),
                "{input:?}"
            );
        }
    }

    #[tokio::test]
    async fn output_that_ends_early_is_told_apart_from_a_malformed_frame() {
        for input in [
            "",
            "Content-Le",
            "Content-Length: 4\r\n",
            "Content-Length: 4\r\n\r\n{}",
        ] {
            let reason = read_frame(&mut input.as_bytes()).await.unwrap_err();
            assert!(
                matches!(reason, CloseReason::OutputClosed),
                "{input:?}: {reason:?}"
            );
        }
        let oversized = "a".repeat(MAX_HEADERS_BYTES + 1).into_bytes();
        for input in [
            b"usage: server\n".as_slice(),
            b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            b"Content-Type: text\r\n\r\n",
            b"Content-Length: 2\r\n\r\n{}",
            b"\xff\r\n",
            &oversized,
        ] {
            let reason = read_frame(&mut &*input).await.unwrap_err();
            assert!(
                matches!(reason, CloseReason::Protocol(_)),
                "{input:?}: {reason:?}"
            );
        }
        // The body is complete, so JSON that ends early is the server's mistake.
        let reason = read_frame(&mut "Content-Length: 1\r\n\r\n{".as_bytes())
            .await
            .unwrap_err();
        assert!(matches!(reason, CloseReason::Decode(_)), "{reason:?}");
    }

    struct FailingRead;

    impl AsyncRead for FailingRead {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(ErrorKind::ConnectionReset.into()))
        }
    }

    #[tokio::test]
    async fn a_failed_read_keeps_its_error() {
        for received in ["", "Content-Length: 4\r\n\r\n{}"] {
            let mut input = BufReader::new(received.as_bytes().chain(FailingRead));
            let reason = read_frame(&mut input).await.unwrap_err();
            assert!(
                matches!(&reason, CloseReason::Read(error) if error.kind() == ErrorKind::ConnectionReset),
                "{received:?}: {reason:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_closed_connection_reports_its_first_reason_even_with_a_full_queue() {
        let (connection, _outgoing) = Connection::new();
        while connection.notify("fixture", Value::Null).is_ok() {}
        let busy = connection.notify("fixture", Value::Null);
        assert!(matches!(busy, Err(ClientError::Busy)), "{busy:?}");
        connection.close(CloseReason::OutputClosed);
        connection.close(CloseReason::Protocol("second"));
        let notified = connection.notify("fixture", Value::Null);
        let requested = connection
            .request::<lsp_types::request::Shutdown>((), Duration::ZERO)
            .await;
        for result in [notified, requested] {
            let Err(ClientError::Closed(Some(reason))) = result else {
                panic!("expected a closed connection and its reason, got {result:?}");
            };
            assert!(matches!(*reason, CloseReason::OutputClosed), "{reason:?}");
        }
    }

    proptest! {
        #[test]
        #[expect(
            clippy::disallowed_methods,
            reason = "the test awaits the writer"
        )]
        fn framed_messages_round_trip_through_fragmented_pipes(values in prop::collection::vec(".{0,64}", 1..10)) {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            runtime.block_on(async {
                let (write,read) = duplex(17);
                let mut read = BufReader::new(read);
                let (sender,mut receiver) = mpsc::channel(values.len());
                let write_task = tokio::spawn(async move { write_frames(write,&mut receiver).await });
                let messages: Vec<_> = values.iter().map(|value| method_message("fixture",json!([value]))).collect();
                for message in &messages { sender.send(message.clone()).await.unwrap(); }
                drop(sender);
                for message in messages { assert_eq!(read_frame(&mut read).await.unwrap(),message); }
                write_task.await.unwrap().unwrap();
            });
        }
    }
}
