//! Incremental Server-Sent Events parser. Owned by #52.
//!
//! [`SseParser`] turns byte chunks into [`SseEvent`]s by the [event stream
//! interpretation] rules of the HTML standard. A chunk may end anywhere: inside
//! a UTF-8 sequence, between the CR and LF of a line break, or in the middle of
//! a field name. The events come out the same however the stream is split.
//!
//! [`SseStream`] wraps a stream of byte chunks, such as
//! `reqwest::Response::bytes_stream`, and yields the events it carries.
//!
//! The parser follows the standard closely:
//!
//! - Lines end at CRLF, LF, or a lone CR.
//! - One leading byte order mark at the start of the stream is dropped.
//! - The stream is decoded as UTF-8, and each invalid sequence becomes
//!   U+FFFD, so arbitrary bytes never fail or panic.
//! - A line starting with `:` is a comment and is ignored.
//! - `data:` lines accumulate, joined with LF, and a blank line dispatches
//!   the event. A block with no `data:` line dispatches nothing.
//! - `event:` sets the event type, which defaults to `message`.
//! - `id:` sets the last event ID unless its value contains NUL. The ID
//!   carries over to later events until the server changes it.
//! - `retry:` sets the reconnection time when its value is all ASCII digits.
//! - Other fields are ignored.
//! - An event that the stream ends before its blank line is discarded.
//!
//! [event stream interpretation]: https://html.spec.whatwg.org/multipage/server-sent-events.html#event-stream-interpretation
//!
//! ```
//! use verona_provider::sse::SseParser;
//!
//! let mut parser = SseParser::new();
//! let mut events = Vec::new();
//! for chunk in [&b"event: ping\r\nda"[..], b"ta: {\"n\":1}\r", b"\n\r\n"] {
//!     events.extend(parser.feed(chunk));
//! }
//! assert_eq!(events.len(), 1);
//! assert_eq!(events[0].event, "ping");
//! assert_eq!(events[0].data, r#"{"n":1}"#);
//! ```

use std::collections::VecDeque;
use std::collections::vec_deque::Drain;
use std::fmt;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::{
    adapter::ProviderStream,
    error::{EventSequenceError, ProviderError},
    event::{DecodedResponse, ProviderEvent, ResponseAccumulator},
};
use futures::{
    future::{self, Either},
    stream::{BoxStream, FusedStream, Stream, StreamExt},
};
use tokio_util::sync::CancellationToken;

/// The UTF-8 byte order mark, dropped once at the start of a stream.
const BOM: &[u8] = b"\xEF\xBB\xBF";

/// The event type of an event with no `event:` field.
pub const DEFAULT_EVENT_TYPE: &str = "message";

/// One dispatched Server-Sent Event.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SseEvent {
    /// The event type: the last `event:` field of the block, or
    /// [`DEFAULT_EVENT_TYPE`] when there was none.
    pub event: String,
    /// The `data:` lines of the block, joined with LF.
    pub data: String,
    /// The last event ID when the event was dispatched. It is empty until the
    /// server sends an `id:` field, and it carries over from earlier events.
    pub id: String,
}

/// An incremental Server-Sent Events parser.
///
/// Feed it byte chunks with [`push`](Self::push) or [`feed`](Self::feed), in
/// order, and take events as they complete. The parser never fails: invalid
/// UTF-8 becomes U+FFFD and malformed lines are ignored, as the standard
/// requires.
#[derive(Debug, Clone, Default)]
pub struct SseParser {
    /// Bytes of a line whose terminator has not arrived yet.
    line: Vec<u8>,
    /// The last chunk ended in CR, so an LF at the start of the next chunk
    /// belongs to the same line break.
    after_cr: bool,
    /// The first line has been processed, so a byte order mark is no longer
    /// possible.
    started: bool,
    /// The data buffer of the event being built.
    data: String,
    /// The event type buffer of the event being built.
    event_type: String,
    /// The last event ID buffer.
    id_buffer: String,
    /// The last event ID as of the last dispatch.
    last_event_id: String,
    /// The reconnection time the server asked for, if any.
    retry: Option<Duration>,
    /// Dispatched events the caller has not taken yet.
    ready: VecDeque<SseEvent>,
}

impl SseParser {
    /// Creates a parser at the start of a stream.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses the next chunk of the stream and queues the events it
    /// completes. Take them with [`next_event`](Self::next_event).
    pub fn push(&mut self, chunk: &[u8]) {
        let mut rest = chunk;
        if self.after_cr
            && let Some((&first, tail)) = rest.split_first()
        {
            self.after_cr = false;
            if first == b'\n' {
                rest = tail;
            }
        }
        while let Some(end) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            let (body, tail) = rest.split_at(end);
            if self.line.is_empty() {
                self.process_line(body);
            } else {
                self.line.extend_from_slice(body);
                let line = std::mem::take(&mut self.line);
                self.process_line(&line);
                self.line = line;
                self.line.clear();
            }
            let Some((&terminator, tail)) = tail.split_first() else {
                break;
            };
            rest = tail;
            if terminator == b'\r' {
                match rest.split_first() {
                    Some((b'\n', tail)) => rest = tail,
                    Some(_) => {}
                    None => self.after_cr = true,
                }
            }
        }
        self.line.extend_from_slice(rest);
    }

    /// Parses the next chunk and drains every event that is ready, including
    /// any queued by earlier calls to [`push`](Self::push).
    pub fn feed(&mut self, chunk: &[u8]) -> Drain<'_, SseEvent> {
        self.push(chunk);
        self.ready.drain(..)
    }

    /// Takes the oldest event that is ready, if any.
    pub fn next_event(&mut self) -> Option<SseEvent> {
        self.ready.pop_front()
    }

    /// Ends the stream. As the standard requires, a final line without a
    /// terminator and an event without its closing blank line are discarded.
    /// Events that are already queued stay queued.
    ///
    /// Returns `true` if the stream ended in the middle of a line or an
    /// event, which usually means it was cut off.
    pub fn finish(&mut self) -> bool {
        let truncated =
            !self.line.is_empty() || !self.data.is_empty() || !self.event_type.is_empty();
        self.line.clear();
        self.data.clear();
        self.event_type.clear();
        self.after_cr = false;
        truncated
    }

    /// The last event ID as of the most recent dispatch, empty if the server
    /// has not sent one.
    #[must_use]
    pub fn last_event_id(&self) -> &str {
        &self.last_event_id
    }

    /// The reconnection time from the most recent valid `retry:` field.
    #[must_use]
    pub fn retry(&self) -> Option<Duration> {
        self.retry
    }

    /// Processes one complete line, without its terminator.
    fn process_line(&mut self, line: &[u8]) {
        let line = if self.started {
            line
        } else {
            self.started = true;
            line.strip_prefix(BOM).unwrap_or(line)
        };
        if line.is_empty() {
            self.dispatch();
            return;
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = match line.split_once(':') {
            // A line that starts with a colon is a comment.
            Some(("", _)) => return,
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (&*line, ""),
        };
        match field {
            "event" => {
                self.event_type.clear();
                self.event_type.push_str(value);
            }
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            "id" if !value.contains('\0') => {
                self.id_buffer.clear();
                self.id_buffer.push_str(value);
            }
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                // All digits, so parsing fails only on overflow.
                let millis = value.parse().unwrap_or(u64::MAX);
                self.retry = Some(Duration::from_millis(millis));
            }
            _ => {}
        }
    }

    /// Dispatches the event being built, if it has any data.
    fn dispatch(&mut self) {
        self.last_event_id.clone_from(&self.id_buffer);
        if self.data.is_empty() {
            self.event_type.clear();
            return;
        }
        if self.data.ends_with('\n') {
            self.data.pop();
        }
        let event = if self.event_type.is_empty() {
            DEFAULT_EVENT_TYPE.to_owned()
        } else {
            std::mem::take(&mut self.event_type)
        };
        self.ready.push_back(SseEvent {
            event,
            data: std::mem::take(&mut self.data),
            id: self.last_event_id.clone(),
        });
    }
}

/// A stream of [`SseEvent`]s parsed from a stream of byte chunks.
///
/// The inner stream yields `Result<B, E>` where `B` is any byte container,
/// such as [`bytes::Bytes`]. Errors pass through in order with the events, and
/// the stream keeps going after one, so the caller decides whether to stop.
/// When the inner stream ends, an event still waiting for its blank line is
/// discarded, as the standard requires.
///
/// ```
/// use futures::{StreamExt, executor::block_on, stream};
/// use verona_provider::sse::SseStream;
///
/// let chunks = stream::iter([
///     Ok::<_, std::io::Error>(&b"data: {\"n\":"[..]),
///     Ok(b"1}\n\ndata: [DONE]\n\n"),
/// ]);
/// let data: Vec<String> = block_on(
///     SseStream::new(chunks)
///         .map(|event| event.map(|event| event.data))
///         .collect::<Vec<_>>(),
/// )
/// .into_iter()
/// .collect::<Result<_, _>>()
/// .unwrap();
/// assert_eq!(data, [r#"{"n":1}"#, "[DONE]"]);
/// ```
pub struct SseStream<S> {
    inner: Pin<Box<S>>,
    parser: SseParser,
    done: bool,
}

impl<S> SseStream<S> {
    /// Wraps a stream of byte chunks. The stream is pinned on the heap, so it
    /// need not be [`Unpin`].
    pub fn new(inner: S) -> Self {
        Self {
            inner: Box::pin(inner),
            parser: SseParser::new(),
            done: false,
        }
    }

    /// The last event ID as of the most recent dispatch, empty if the server
    /// has not sent one.
    #[must_use]
    pub fn last_event_id(&self) -> &str {
        self.parser.last_event_id()
    }

    /// The reconnection time from the most recent valid `retry:` field.
    #[must_use]
    pub fn retry(&self) -> Option<Duration> {
        self.parser.retry()
    }
}

impl<S> fmt::Debug for SseStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SseStream")
            .field("parser", &self.parser)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<S, B, E> Stream for SseStream<S>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    type Item = Result<SseEvent, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(event) = this.parser.next_event() {
                return Poll::Ready(Some(Ok(event)));
            }
            if this.done {
                return Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(chunk))) => this.parser.push(chunk.as_ref()),
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => {
                    this.done = true;
                    if this.parser.finish() {
                        verona_log::debug!("SSE stream ended in the middle of an event");
                    }
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let ready = self.parser.ready.len();
        (ready, self.done.then_some(ready))
    }
}

impl<S, B, E> FusedStream for SseStream<S>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    fn is_terminated(&self) -> bool {
        self.done && self.parser.ready.is_empty()
    }
}

/// Provider-specific mapping used by [`decoded_stream`] to decode one response.
pub trait SseDecoder {
    /// Decode a dispatched SSE frame into zero or more canonical events.
    ///
    /// # Errors
    ///
    /// Returns the provider error or a protocol violation from this frame.
    fn decode(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError>;
    /// Whether the provider's terminal event was received.
    fn is_finished(&self) -> bool;
    /// Validate that the body ended at a complete response.
    ///
    /// # Errors
    ///
    /// Returns a transport failure on a premature end of stream.
    fn finish(&mut self) -> Result<(), ProviderError>;
    /// Attach provider and request context to a canonical sequence failure.
    fn sequence_error(&self, error: EventSequenceError) -> ProviderError;
}

/// Decode an SSE body, honoring cancellation and preserving already-yielded
/// canonical output in [`ProviderError::StreamInterrupted`] on failure.
pub fn decoded_stream<S, B, D>(decoder: D, chunks: S, cancel: CancellationToken) -> ProviderStream
where
    S: Stream<Item = Result<B, ProviderError>> + Send + 'static,
    B: AsRef<[u8]> + Send + 'static,
    D: SseDecoder + Send + 'static,
{
    decoded_events(decoder, SseStream::new(chunks), cancel)
}

// Both SSE and WebSocket feed complete messages through the same accumulator.
pub(super) fn decoded_events<S, D>(
    decoder: D,
    events: S,
    cancel: CancellationToken,
) -> ProviderStream
where
    S: Stream<Item = Result<SseEvent, ProviderError>> + Send + Unpin + 'static,
    D: SseDecoder + Send + 'static,
{
    decode_with_completion(decoder, events, cancel, |_, _| {})
}

// A reusable socket must move back to its owner only after the decoder
// accepted the terminal frame and the caller consumed the entire turn (#586).
pub(super) trait EventSource {
    fn next_event(
        &mut self,
    ) -> impl Future<Output = Option<Result<SseEvent, ProviderError>>> + Send;
}

impl<S: Stream<Item = Result<SseEvent, ProviderError>> + Unpin + Send> EventSource for S {
    async fn next_event(&mut self) -> Option<Result<SseEvent, ProviderError>> {
        self.next().await
    }
}

pub(super) fn decode_with_completion<'a, S, D>(
    decoder: D,
    events: S,
    cancel: CancellationToken,
    complete: impl FnOnce(S, DecodedResponse) + Send + 'a,
) -> BoxStream<'a, Result<ProviderEvent, ProviderError>>
where
    S: EventSource + Send + 'a,
    D: SseDecoder + Send + 'a,
{
    let reader = Reader {
        events,
        decoder,
        accumulator: ResponseAccumulator::new(),
        ready: VecDeque::new(),
        yielded: false,
        done: false,
        cancel,
    };
    futures::stream::unfold(
        (reader, Some(complete)),
        |(mut reader, complete)| async move {
            if let Some(item) = reader.next().await {
                let complete = if item.is_ok() { complete } else { None };
                return Some((item, (reader, complete)));
            }
            if let Some(complete) = complete
                && !reader.cancel.is_cancelled()
            {
                let response = reader.accumulator.finish();
                if response.is_complete() {
                    complete(reader.events, response);
                }
            }
            None
        },
    )
    .boxed()
}

/// The state behind [`decoded_stream`].
struct Reader<S, D> {
    events: S,
    decoder: D,
    /// Everything yielded so far, for an interruption to carry.
    accumulator: ResponseAccumulator,
    /// Decoded events not yet yielded.
    ready: VecDeque<ProviderEvent>,
    /// Whether any event has been yielded.
    yielded: bool,
    /// Whether the stream has ended.
    done: bool,
    cancel: CancellationToken,
}

impl<S: EventSource, D: SseDecoder> Reader<S, D> {
    async fn next(&mut self) -> Option<Result<ProviderEvent, ProviderError>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                if let Err(error) = self.accumulator.apply(&event) {
                    let cause = self.decoder.sequence_error(error);
                    return Some(Err(self.fail(cause)));
                }
                self.yielded = true;
                return Some(Ok(event));
            }
            if self.done {
                return None;
            }
            if self.decoder.is_finished() {
                self.done = true;
                return self
                    .decoder
                    .finish()
                    .err()
                    .map(|cause| Err(self.fail(cause)));
            }
            let next = if self.cancel.is_cancelled() {
                None
            } else {
                let cancelled = pin!(self.cancel.cancelled());
                let next_event = pin!(self.events.next_event());
                match future::select(next_event, cancelled).await {
                    Either::Left((next, _)) => Some(next),
                    Either::Right(((), _)) => None,
                }
            };
            let failure = match next {
                None => ProviderError::Cancelled,
                Some(Some(Ok(event))) => match self.decoder.decode(&event) {
                    Ok(events) => {
                        self.ready.extend(events);
                        continue;
                    }
                    Err(error) => error,
                },
                Some(Some(Err(error))) => error,
                Some(None) => match self.decoder.finish() {
                    Ok(()) => continue,
                    Err(error) => error,
                },
            };
            return Some(Err(self.fail(failure)));
        }
    }

    /// End the stream with `cause`, wrapped as an interruption if events
    /// were already yielded.
    fn fail(&mut self, cause: ProviderError) -> ProviderError {
        self.done = true;
        self.ready.clear();
        if self.yielded {
            ProviderError::StreamInterrupted {
                cause: Box::new(cause),
                decoded: Box::new(self.accumulator.snapshot()),
            }
        } else {
            cause
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::executor::block_on;
    use futures::stream;
    use proptest::prelude::*;

    fn ev(event: &str, data: &str, id: &str) -> SseEvent {
        SseEvent {
            event: event.to_owned(),
            data: data.to_owned(),
            id: id.to_owned(),
        }
    }

    fn msg(data: &str) -> SseEvent {
        ev(DEFAULT_EVENT_TYPE, data, "")
    }

    /// The events, last event ID and retry after parsing `chunks` in order.
    type Outcome = (Vec<SseEvent>, String, Option<Duration>);

    fn parse_chunks<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Outcome {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk));
        }
        parser.finish();
        events.extend(parser.feed(b""));
        (events, parser.last_event_id().to_owned(), parser.retry())
    }

    fn parse_whole(bytes: &[u8]) -> Outcome {
        parse_chunks([bytes])
    }

    /// Splits `bytes` at the given offsets, which must be sorted.
    fn split_at_offsets<'a>(bytes: &'a [u8], offsets: &[usize]) -> Vec<&'a [u8]> {
        let mut chunks = Vec::new();
        let mut start = 0;
        for &offset in offsets {
            chunks.push(&bytes[start..offset]);
            start = offset;
        }
        chunks.push(&bytes[start..]);
        chunks
    }

    struct Fixture {
        name: &'static str,
        input: &'static [u8],
        events: Vec<SseEvent>,
        last_event_id: &'static str,
        retry: Option<Duration>,
    }

    #[expect(clippy::too_many_lines, reason = "one flat table of fixtures")]
    fn fixtures() -> Vec<Fixture> {
        vec![
            Fixture {
                name: "spec: multi-line data",
                input: b"data: YHOO\ndata: +2\ndata: 10\n\n",
                events: vec![msg("YHOO\n+2\n10")],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "spec: comments and ids",
                input: b": test stream\n\ndata: first event\nid: 1\n\n\
                         data:second event\nid\n\ndata:  third event\n\n",
                events: vec![
                    ev("message", "first event", "1"),
                    msg("second event"),
                    msg(" third event"),
                ],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "spec: empty data and unterminated final event",
                input: b"data\n\ndata\ndata\n\ndata:",
                events: vec![msg(""), msg("\n")],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "spec: one optional space",
                input: b"data:test\n\ndata: test\n\n",
                events: vec![msg("test"), msg("test")],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "anthropic messages, CRLF",
                input: b"event: message_start\r\n\
                         data: {\"type\":\"message_start\"}\r\n\r\n\
                         event: ping\r\ndata: {\"type\": \"ping\"}\r\n\r\n\
                         event: content_block_delta\r\n\
                         data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"h\xC3\xA9llo \xF0\x9F\x91\x8B\"}}\r\n\r\n\
                         event: message_stop\r\ndata: {\"type\":\"message_stop\"}\r\n\r\n",
                events: vec![
                    ev("message_start", r#"{"type":"message_start"}"#, ""),
                    ev("ping", r#"{"type": "ping"}"#, ""),
                    ev(
                        "content_block_delta",
                        "{\"type\":\"content_block_delta\",\"delta\":{\"text\":\"h\u{e9}llo \u{1F44B}\"}}",
                        "",
                    ),
                    ev("message_stop", r#"{"type":"message_stop"}"#, ""),
                ],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "openai chat completions with keep-alive comment and DONE",
                input: b": OPENROUTER PROCESSING\n\n\
                         data: {\"choices\":[{\"delta\":{\"content\":\"\xE4\xBD\xA0\xE5\xA5\xBD\"}}]}\n\n\
                         data: [DONE]\n\n",
                events: vec![
                    msg("{\"choices\":[{\"delta\":{\"content\":\"\u{4f60}\u{597d}\"}}]}"),
                    msg("[DONE]"),
                ],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "lone CR line endings, BOM, retry and ids",
                input: b"\xEF\xBB\xBFretry: 1500\rid: a\revent: x\rdata: 1\r\r\
                         data: 2\rid: b\0c\r\rretry: 15x\rid\rdata: 3\r\r",
                events: vec![ev("x", "1", "a"), ev("message", "2", "a"), msg("3")],
                last_event_id: "",
                retry: Some(Duration::from_millis(1500)),
            },
            Fixture {
                name: "event type without data dispatches nothing and resets",
                input: b"event: lonely\n\ndata: after\n\nevent: e\ndata\n\n",
                events: vec![msg("after"), ev("e", "", "")],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "unknown fields, no-colon fields, case sensitivity",
                input: b"Data: no\nfoo: bar\nevent\ndata:x:y\nretry\nretry: \ndata\n\n",
                events: vec![msg("x:y\n")],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "invalid UTF-8 becomes U+FFFD",
                input: b"data: a\xFFb\xC3\n\ndata: \xF0\x9F\x91\n\n",
                events: vec![msg("a\u{FFFD}b\u{FFFD}"), msg("\u{FFFD}")],
                last_event_id: "",
                retry: None,
            },
            Fixture {
                name: "BOM only at the start, last id carries over",
                input: b"id: 7\ndata: a\n\n\xEF\xBB\xBFdata: b\n\ndata: c\nid: 8\n\ndata: d\n",
                events: vec![ev("message", "a", "7"), ev("message", "c", "8")],
                last_event_id: "8",
                retry: None,
            },
            Fixture {
                name: "mixed terminators, blank line after CR",
                input: b"data: a\r\n\rdata: b\r\r\ndata: c\n\r\n",
                events: vec![msg("a"), msg("b"), msg("c")],
                last_event_id: "",
                retry: None,
            },
        ]
    }

    #[test]
    fn fixtures_parse_whole() {
        for fixture in fixtures() {
            let (events, last_event_id, retry) = parse_whole(fixture.input);
            assert_eq!(events, fixture.events, "{}", fixture.name);
            assert_eq!(last_event_id, fixture.last_event_id, "{}", fixture.name);
            assert_eq!(retry, fixture.retry, "{}", fixture.name);
        }
    }

    #[test]
    fn fixtures_split_at_every_offset() {
        for fixture in fixtures() {
            let expected = parse_whole(fixture.input);
            for cut in 0..=fixture.input.len() {
                let chunks = split_at_offsets(fixture.input, &[cut]);
                assert_eq!(
                    parse_chunks(chunks),
                    expected,
                    "{} split at {cut}",
                    fixture.name
                );
            }
        }
    }

    #[test]
    fn fixtures_split_at_every_pair_of_offsets() {
        for fixture in fixtures() {
            let expected = parse_whole(fixture.input);
            let len = fixture.input.len();
            for first in 0..=len {
                for second in first..=len {
                    let chunks = split_at_offsets(fixture.input, &[first, second]);
                    assert_eq!(
                        parse_chunks(chunks),
                        expected,
                        "{} split at {first} and {second}",
                        fixture.name
                    );
                }
            }
        }
    }

    #[test]
    fn fixtures_one_byte_at_a_time() {
        for fixture in fixtures() {
            let chunks = fixture.input.chunks(1);
            assert_eq!(
                parse_chunks(chunks),
                parse_whole(fixture.input),
                "{}",
                fixture.name
            );
        }
    }

    #[test]
    fn fixtures_through_the_stream_adapter() {
        for fixture in fixtures() {
            let chunks = fixture
                .input
                .chunks(3)
                .map(Ok::<_, std::convert::Infallible>);
            let mut sse = SseStream::new(stream::iter(chunks));
            let events: Vec<SseEvent> = block_on((&mut sse).map(Result::unwrap).collect());
            assert_eq!(events, fixture.events, "{}", fixture.name);
            assert_eq!(
                sse.last_event_id(),
                fixture.last_event_id,
                "{}",
                fixture.name
            );
            assert_eq!(sse.retry(), fixture.retry, "{}", fixture.name);
            assert!(sse.is_terminated());
        }
    }

    #[test]
    fn stream_passes_errors_through_in_order() {
        let chunks = stream::iter([Ok(&b"data: a\n\ndata: "[..]), Err("boom"), Ok(b"b\n\n")]);
        let items: Vec<Result<SseEvent, &str>> = block_on(SseStream::new(chunks).collect());
        assert_eq!(items, [Ok(msg("a")), Err("boom"), Ok(msg("b"))]);
    }

    #[test]
    fn stream_accepts_bytes_chunks() {
        let chunks = stream::iter([
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"data: x")),
            Ok(bytes::Bytes::from_static(b"\n\n")),
        ]);
        let items: Vec<SseEvent> = block_on(SseStream::new(chunks).map(Result::unwrap).collect());
        assert_eq!(items, [msg("x")]);
    }

    #[test]
    fn finish_reports_truncation() {
        let mut parser = SseParser::new();
        parser.push(b"data: a\n\n");
        assert!(!parser.finish());
        assert_eq!(parser.next_event(), Some(msg("a")));

        let mut parser = SseParser::new();
        parser.push(b"data: a\n");
        assert!(parser.finish());
        assert_eq!(parser.next_event(), None);

        let mut parser = SseParser::new();
        parser.push(b": partial comment");
        assert!(parser.finish());
    }

    #[test]
    fn retry_overflow_saturates() {
        let (_, _, retry) = parse_whole(b"retry: 99999999999999999999999\n\n");
        assert_eq!(retry, Some(Duration::from_millis(u64::MAX)));
    }

    /// One line of a generated event stream.
    #[derive(Debug, Clone)]
    enum Line {
        Data(String),
        BareData,
        Event(String),
        Id(String),
        BareId,
        Retry(String),
        Comment(String),
        Unknown(&'static str, String),
    }

    /// A generated stream: blocks of lines, each block closed by a blank line
    /// unless it is the last and `closed` is false.
    #[derive(Debug, Clone)]
    struct Script {
        bom: bool,
        blocks: Vec<Vec<Line>>,
        closed: bool,
        /// Line terminators, used in turn: 0 is LF, 1 is CRLF, 2 is CR.
        terminators: Vec<u8>,
        /// Whether a value that does not start with a space gets one after
        /// the colon, used in turn.
        spaces: Vec<bool>,
    }

    fn value() -> impl Strategy<Value = String> {
        "[^\r\n]{0,12}"
    }

    fn line() -> impl Strategy<Value = Line> {
        prop_oneof![
            4 => value().prop_map(Line::Data),
            1 => Just(Line::BareData),
            2 => value().prop_map(Line::Event),
            1 => value().prop_map(Line::Id),
            1 => Just(Line::BareId),
            1 => prop_oneof!["[0-9]{1,6}", value()].prop_map(Line::Retry),
            1 => value().prop_map(Line::Comment),
            1 => (
                prop::sample::select(&["Data", "DATA", "foo", "ev", "data ", "ids"][..]),
                value()
            )
                .prop_map(|(field, value)| Line::Unknown(field, value)),
        ]
    }

    fn script() -> impl Strategy<Value = Script> {
        (
            any::<bool>(),
            prop::collection::vec(prop::collection::vec(line(), 0..5), 0..6),
            any::<bool>(),
            prop::collection::vec(0u8..3, 1..8),
            prop::collection::vec(any::<bool>(), 1..8),
        )
            .prop_map(|(bom, blocks, closed, terminators, spaces)| Script {
                bom,
                blocks,
                closed,
                terminators,
                spaces,
            })
    }

    impl Script {
        /// Renders the script to bytes.
        fn render(&self) -> Vec<u8> {
            let mut out = Vec::new();
            if self.bom {
                out.extend_from_slice(BOM);
            }
            let mut terminators = self.terminators.iter().cycle();
            let mut spaces = self.spaces.iter().cycle();
            let mut after_cr = false;
            let mut emit = |out: &mut Vec<u8>, text: &str| {
                out.extend_from_slice(text.as_bytes());
                let mut terminator = match terminators.next() {
                    Some(0) => "\n",
                    Some(1) => "\r\n",
                    _ => "\r",
                };
                // A blank line right after a lone CR must not start with LF,
                // or the two would read as one CRLF.
                if text.is_empty() && after_cr && terminator.starts_with('\n') {
                    terminator = "\r";
                }
                after_cr = terminator == "\r";
                out.extend_from_slice(terminator.as_bytes());
            };
            let mut field = |name: &str, value: &str| {
                let space = value.starts_with(' ') || *spaces.next().unwrap_or(&false);
                format!("{name}:{}{value}", if space { " " } else { "" })
            };
            let last = self.blocks.len().saturating_sub(1);
            for (index, block) in self.blocks.iter().enumerate() {
                for line in block {
                    let text = match line {
                        Line::Data(value) => field("data", value),
                        Line::BareData => "data".to_owned(),
                        Line::Event(value) => field("event", value),
                        Line::Id(value) => field("id", value),
                        Line::BareId => "id".to_owned(),
                        Line::Retry(value) => field("retry", value),
                        Line::Comment(text) => format!(":{text}"),
                        Line::Unknown(name, value) => field(name, value),
                    };
                    emit(&mut out, &text);
                }
                if index != last || self.closed {
                    emit(&mut out, "");
                }
            }
            out
        }

        /// The outcome the standard prescribes, worked out from the lines
        /// rather than the bytes.
        fn expected(&self) -> Outcome {
            let mut events = Vec::new();
            let mut id = String::new();
            let mut retry = None;
            let last = self.blocks.len().saturating_sub(1);
            for (index, block) in self.blocks.iter().enumerate() {
                let mut data: Option<String> = None;
                let mut event = String::new();
                for line in block {
                    match line {
                        Line::Data(value) => {
                            let data = data.get_or_insert_with(String::new);
                            data.push_str(value);
                            data.push('\n');
                        }
                        Line::BareData => data.get_or_insert_with(String::new).push('\n'),
                        Line::Event(value) => event.clone_from(value),
                        Line::Id(value) if !value.contains('\0') => id.clone_from(value),
                        Line::BareId => id.clear(),
                        Line::Retry(value)
                            if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) =>
                        {
                            retry = Some(Duration::from_millis(value.parse().unwrap()));
                        }
                        _ => {}
                    }
                }
                let dispatched = index != last || self.closed;
                if let (true, Some(mut data)) = (dispatched, data) {
                    data.pop();
                    if event.is_empty() {
                        event = DEFAULT_EVENT_TYPE.to_owned();
                    }
                    events.push(ev(&event, &data, &id));
                }
            }
            // An unclosed last block never dispatches, so its ID never becomes
            // the last event ID. Work that out separately.
            let last_event_id = if self.closed || self.blocks.is_empty() {
                id
            } else {
                let mut id = String::new();
                for block in &self.blocks[..last] {
                    for line in block {
                        match line {
                            Line::Id(value) if !value.contains('\0') => id.clone_from(value),
                            Line::BareId => id.clear(),
                            _ => {}
                        }
                    }
                }
                id
            };
            (events, last_event_id, retry)
        }
    }

    /// Sorted cut points within `0..=len`.
    fn cuts(len: usize, indexes: &[prop::sample::Index]) -> Vec<usize> {
        let mut cuts: Vec<usize> = indexes.iter().map(|index| index.index(len + 1)).collect();
        cuts.sort_unstable();
        cuts
    }

    proptest! {
        #[test]
        fn any_chunking_of_a_valid_stream_yields_the_prescribed_events(
            script in script(),
            indexes in prop::collection::vec(any::<prop::sample::Index>(), 0..10),
        ) {
            let bytes = script.render();
            let expected = script.expected();
            prop_assert_eq!(&parse_whole(&bytes), &expected);
            let chunks = split_at_offsets(&bytes, &cuts(bytes.len(), &indexes));
            prop_assert_eq!(&parse_chunks(chunks), &expected);
        }

        #[test]
        fn arbitrary_bytes_never_panic_and_chunking_does_not_matter(
            bytes in prop::collection::vec(
                prop_oneof![
                    3 => any::<u8>(),
                    1 => prop::sample::select(&b"\r\n:"[..]),
                ],
                0..256,
            ),
            indexes in prop::collection::vec(any::<prop::sample::Index>(), 0..10),
        ) {
            let expected = parse_whole(&bytes);
            let chunks = split_at_offsets(&bytes, &cuts(bytes.len(), &indexes));
            prop_assert_eq!(parse_chunks(chunks), expected);
        }
    }
}
