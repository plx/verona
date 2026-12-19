//! Framing, request IDs and cancellation for the stdio client (#148).

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_lsp::ResponseError;
use lsp_types::request::Request;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::client::ClientError;

const MAX_HEADERS_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

pub(super) async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Value> {
    let mut remaining = MAX_HEADERS_BYTES;
    let mut length = None;
    loop {
        let mut line = String::new();
        let n = (&mut *reader)
            .take(remaining as u64)
            .read_line(&mut line)
            .await?;
        if n == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "language server closed stdout",
            ));
        }
        remaining -= n;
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
    reader.read_exact(&mut bytes).await?;
    let message: Value = serde_json::from_slice(&bytes)?;
    if message["jsonrpc"] != "2.0" {
        return Err(invalid("invalid JSON-RPC version"));
    }
    Ok(message)
}

pub(super) async fn write_frames(
    mut writer: impl AsyncWrite + Unpin,
    mut outgoing: mpsc::Receiver<Value>,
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

type Replies = HashMap<i32, oneshot::Sender<Result<Value, ResponseError>>>;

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

impl<T> From<mpsc::error::TrySendError<T>> for ClientError {
    fn from(error: mpsc::error::TrySendError<T>) -> Self {
        match error {
            mpsc::error::TrySendError::Full(_) => ClientError::Busy,
            mpsc::error::TrySendError::Closed(_) => ClientError::Closed,
        }
    }
}

#[derive(Debug)]
pub(super) struct Connection {
    outgoing: mpsc::Sender<Value>,
    pending: Mutex<Option<Requests>>,
}

impl Connection {
    pub(super) fn new() -> (Arc<Self>, mpsc::Receiver<Value>) {
        let (outgoing, reader) = mpsc::channel(256);
        (
            Arc::new(Self {
                outgoing,
                pending: Mutex::new(Some(Requests::default())),
            }),
            reader,
        )
    }

    pub(super) fn close(&self) {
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

    pub(super) async fn writable(&self) -> Result<(), ClientError> {
        let permit = self
            .outgoing
            .reserve()
            .await
            .map_err(|_| ClientError::Closed)?;
        drop(permit);
        Ok(())
    }

    fn send(&self, value: Value) -> Result<(), ClientError> {
        self.outgoing.try_send(value).map_err(ClientError::from)
    }

    pub(super) fn notify(&self, method: &str, params: Value) -> Result<(), ClientError> {
        if self.is_closed() {
            return Err(ClientError::Closed);
        }
        self.send(method_message(method, params))
    }

    pub(super) async fn reply(&self, value: Value) -> Result<(), ClientError> {
        self.outgoing
            .send(value)
            .await
            .map_err(|_| ClientError::Closed)
    }

    pub(super) fn deliver(&self, message: &Value) -> Result<(), ClientError> {
        let id = message["id"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .ok_or(ClientError::Protocol("invalid response id"))?;
        let result = match (message.get("error"), message.get("result")) {
            (Some(error), None) => Err(serde_json::from_value(error.clone())?),
            (None, Some(result)) => Ok(result.clone()),
            _ => return Err(ClientError::Protocol("invalid response payload")),
        };
        if let Some(tx) = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|p| p.replies.remove(&id))
        {
            let _ = tx.send(result);
        }
        Ok(())
    }

    pub(super) async fn request<R: Request>(
        &self,
        params: R::Params,
        limit: Duration,
    ) -> Result<R::Result, ClientError> {
        let mut message = method_message(R::METHOD, serde_json::to_value(params)?);
        let (tx, rx) = oneshot::channel();
        let cancel = self
            .outgoing
            .clone()
            .try_reserve_owned()
            .map_err(ClientError::from)?;
        let id = {
            let mut lock = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let pending = lock.as_mut().ok_or(ClientError::Closed)?;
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
        let response = timeout(limit, rx)
            .await
            .map_err(|_| ClientError::Timeout(R::METHOD))?
            .map_err(|_| ClientError::Closed)??;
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
    use tokio::io::{BufReader, duplex};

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

    proptest! {
        #[test]
        fn framed_messages_round_trip_through_fragmented_pipes(values in prop::collection::vec(".{0,64}", 1..10)) {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            runtime.block_on(async {
                let (write,read) = duplex(17);
                let mut read = BufReader::new(read);
                let (sender,receiver) = mpsc::channel(values.len());
                let write_task = tokio::spawn(write_frames(write,receiver));
                let messages: Vec<_> = values.iter().map(|value| method_message("fixture",json!([value]))).collect();
                for message in &messages { sender.send(message.clone()).await.unwrap(); }
                drop(sender);
                for message in messages { assert_eq!(read_frame(&mut read).await.unwrap(),message); }
                write_task.await.unwrap().unwrap();
            });
        }
    }
}
