//! Owned by #65: Process manager: spawn, time out, kill the tree, capture output.
//!
//! Output capture with a byte cap. A capped buffer keeps the first bytes it
//! sees (the head) and the most recent bytes (the tail), and counts what fell
//! in between, so a long build log still shows how it started and how it
//! ended. Bytes are kept as they arrive: nothing here assumes UTF-8, and
//! [`CapturedOutput::to_lossy_string`] is the only place text is decoded.

use std::collections::VecDeque;
use std::fmt;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::oneshot;

/// The default cap for one captured stream: 1 MiB, split evenly between the
/// head and the tail.
pub const DEFAULT_MAX_BYTES: usize = 1024 * 1024;

/// Size of each read from a pipe.
const READ_CHUNK: usize = 8 * 1024;

/// How many bytes a capture keeps from the start and from the end of a
/// stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OutputLimit {
    head: usize,
    tail: usize,
}

impl OutputLimit {
    /// Keep at most `max_bytes`, split evenly between the head and the tail.
    /// An odd byte goes to the tail.
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        let head = max_bytes / 2;
        Self {
            head,
            tail: max_bytes - head,
        }
    }

    /// Keep `head` bytes from the start and `tail` bytes from the end.
    #[must_use]
    pub const fn with_split(head: usize, tail: usize) -> Self {
        Self { head, tail }
    }

    /// Bytes kept from the start of the stream.
    #[must_use]
    pub const fn head(self) -> usize {
        self.head
    }

    /// Bytes kept from the end of the stream.
    #[must_use]
    pub const fn tail(self) -> usize {
        self.tail
    }

    /// The most bytes a capture with this limit holds.
    #[must_use]
    pub const fn max_bytes(self) -> usize {
        self.head.saturating_add(self.tail)
    }
}

impl Default for OutputLimit {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BYTES)
    }
}

/// A growing capture that keeps the head and the tail of a byte stream.
///
/// Memory use never exceeds the [`OutputLimit`], however much is pushed.
#[derive(Clone, Debug)]
pub struct OutputBuffer {
    limit: OutputLimit,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl OutputBuffer {
    /// An empty buffer with the given limit.
    #[must_use]
    pub fn new(limit: OutputLimit) -> Self {
        Self {
            limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    /// Append bytes to the stream. Once the head is full, older tail bytes
    /// are dropped to make room for newer ones.
    pub fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);

        let room = self.limit.head.saturating_sub(self.head.len());
        let (to_head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(to_head);

        let tail_cap = self.limit.tail;
        if rest.len() >= tail_cap {
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - tail_cap..]);
        } else {
            let overflow = (self.tail.len() + rest.len()).saturating_sub(tail_cap);
            self.tail.drain(..overflow);
            self.tail.extend(rest);
        }
    }

    /// Bytes pushed so far, including any that were dropped.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.total
    }

    /// Stop capturing and return what was kept.
    #[must_use]
    pub fn finish(self) -> CapturedOutput {
        CapturedOutput {
            head: self.head,
            tail: self.tail.into(),
            total: self.total,
        }
    }
}

/// What a capture kept of one stream: the head, the tail, and how many bytes
/// were dropped between them.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
}

impl CapturedOutput {
    /// The first bytes of the stream.
    #[must_use]
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// The last bytes of the stream. Empty when the whole stream fit in the
    /// head.
    #[must_use]
    pub fn tail(&self) -> &[u8] {
        &self.tail
    }

    /// Every byte the stream produced, including dropped ones.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.total
    }

    /// Bytes dropped between the head and the tail.
    #[must_use]
    pub fn omitted_bytes(&self) -> u64 {
        self.total
            .saturating_sub(self.head.len() as u64)
            .saturating_sub(self.tail.len() as u64)
    }

    /// Whether any bytes were dropped.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.omitted_bytes() > 0
    }

    /// The kept bytes, head then tail. When [`is_truncated`](Self::is_truncated)
    /// is false this is the whole stream.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.head.len() + self.tail.len());
        bytes.extend_from_slice(&self.head);
        bytes.extend_from_slice(&self.tail);
        bytes
    }

    /// Decode the kept bytes as text, replacing invalid UTF-8 with U+FFFD.
    ///
    /// When bytes were dropped, a line such as `[... 1024 bytes omitted ...]`
    /// marks the gap. Use [`to_lossy_string_with`](Self::to_lossy_string_with)
    /// to word the notice differently.
    #[must_use]
    pub fn to_lossy_string(&self) -> String {
        self.to_lossy_string_with(|omitted| format!("\n[... {omitted} bytes omitted ...]\n"))
    }

    /// Decode the kept bytes as text, with `notice` rendering the gap.
    ///
    /// `notice` is called only when bytes were dropped, with the number of
    /// bytes that do not appear in the result. That count includes the parts
    /// of any character the cut split, which are left out rather than shown
    /// as U+FFFD.
    pub fn to_lossy_string_with(&self, notice: impl FnOnce(u64) -> String) -> String {
        if !self.is_truncated() {
            return String::from_utf8_lossy(&self.to_bytes()).into_owned();
        }
        let head_cut = incomplete_suffix_len(&self.head);
        let tail_cut = continuation_prefix_len(&self.tail);
        let head = &self.head[..self.head.len() - head_cut];
        let tail = &self.tail[tail_cut..];
        let omitted = self.omitted_bytes() + (head_cut + tail_cut) as u64;

        let mut text = String::from_utf8_lossy(head).into_owned();
        text.push_str(&notice(omitted));
        text.push_str(&String::from_utf8_lossy(tail));
        text
    }
}

impl fmt::Debug for CapturedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedOutput")
            .field("head", &String::from_utf8_lossy(&self.head))
            .field("tail", &String::from_utf8_lossy(&self.tail))
            .field("total", &self.total)
            .finish()
    }
}

/// The length of an unfinished UTF-8 sequence at the end of `bytes`, or zero.
fn incomplete_suffix_len(bytes: &[u8]) -> usize {
    for back in 1..=3.min(bytes.len()) {
        let start = bytes.len() - back;
        if is_continuation(bytes[start]) {
            continue;
        }
        return match std::str::from_utf8(&bytes[start..]) {
            Err(error) if error.valid_up_to() == 0 && error.error_len().is_none() => back,
            _ => 0,
        };
    }
    0
}

/// The number of UTF-8 continuation bytes at the start of `bytes`, at most
/// three: the rest of a character whose start was dropped.
fn continuation_prefix_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take(3)
        .take_while(|byte| is_continuation(**byte))
        .count()
}

fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// Identify a pipe in a diagnostic without recording any bytes from it.
#[derive(verona_log::Loggable)]
pub(crate) enum StandardStream {
    Stdin,
    Stdout,
    Stderr,
}

/// Whether stdout and stderr are captured apart or together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaptureMode {
    /// Capture each stream in its own buffer, each with the full limit.
    #[default]
    Separate,
    /// Capture both streams into one buffer, in the order reads complete.
    /// The two streams are still separate pipes, so the order of output
    /// written close together is not guaranteed.
    Combined,
}

/// The captured output of a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapturedStreams {
    /// Stdout and stderr, captured apart.
    Separate {
        /// What the process wrote to stdout.
        stdout: CapturedOutput,
        /// What the process wrote to stderr.
        stderr: CapturedOutput,
    },
    /// Stdout and stderr, captured into one buffer.
    Combined(CapturedOutput),
}

/// Read both pipes until each reaches end of file or `stop` fires, and return
/// what was captured.
///
/// `stop` fires when it receives a value or its sender is dropped. A read
/// error ends that stream and is logged, so a capture always returns.
pub(crate) async fn pump<O, E>(
    stdout: Option<O>,
    stderr: Option<E>,
    mode: CaptureMode,
    limit: OutputLimit,
    mut stop: oneshot::Receiver<()>,
) -> CapturedStreams
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
{
    let mut stdout = stdout;
    let mut stderr = stderr;
    let mut out_buf = vec![0u8; READ_CHUNK];
    let mut err_buf = vec![0u8; READ_CHUNK];
    let mut first = OutputBuffer::new(limit);
    let mut second = OutputBuffer::new(limit);

    while stdout.is_some() || stderr.is_some() {
        tokio::select! {
            read = read_some(&mut stdout, &mut out_buf), if stdout.is_some() => {
                match read {
                    Ok(0) => stdout = None,
                    Ok(n) => first.push(&out_buf[..n]),
                    Err(error) => {
                        verona_log::warn!("reading stdout failed; ending its capture";
                            stream = StandardStream::Stdout, error
                        );
                        stdout = None;
                    }
                }
            }
            read = read_some(&mut stderr, &mut err_buf), if stderr.is_some() => {
                let sink = match mode {
                    CaptureMode::Separate => &mut second,
                    CaptureMode::Combined => &mut first,
                };
                match read {
                    Ok(0) => stderr = None,
                    Ok(n) => sink.push(&err_buf[..n]),
                    Err(error) => {
                        verona_log::warn!("reading stderr failed; ending its capture";
                            stream = StandardStream::Stderr, error
                        );
                        stderr = None;
                    }
                }
            }
            _ = &mut stop => break,
        }
    }

    match mode {
        CaptureMode::Separate => CapturedStreams::Separate {
            stdout: first.finish(),
            stderr: second.finish(),
        },
        CaptureMode::Combined => CapturedStreams::Combined(first.finish()),
    }
}

async fn read_some<R: AsyncRead + Unpin>(
    reader: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match reader {
        Some(reader) => reader.read(buf).await,
        None => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(limit: OutputLimit, chunks: &[&[u8]]) -> CapturedOutput {
        let mut buffer = OutputBuffer::new(limit);
        for chunk in chunks {
            buffer.push(chunk);
        }
        buffer.finish()
    }

    #[test]
    fn short_output_is_kept_whole() {
        let out = capture(OutputLimit::new(16), &[b"hello ", b"world"]);
        assert!(!out.is_truncated());
        assert_eq!(out.to_bytes(), b"hello world");
        assert_eq!(out.total_bytes(), 11);
        assert_eq!(out.to_lossy_string(), "hello world");
    }

    #[test]
    fn output_exactly_at_the_cap_is_not_truncated() {
        let out = capture(OutputLimit::new(8), &[b"abcd", b"efgh"]);
        assert!(!out.is_truncated());
        assert_eq!(out.head(), b"abcd");
        assert_eq!(out.tail(), b"efgh");
        assert_eq!(out.to_lossy_string(), "abcdefgh");
    }

    #[test]
    fn cap_keeps_head_and_tail_and_counts_the_gap() {
        let out = capture(OutputLimit::new(8), &[b"0123456789", b"abcdefghij"]);
        assert!(out.is_truncated());
        assert_eq!(out.head(), b"0123");
        assert_eq!(out.tail(), b"ghij");
        assert_eq!(out.total_bytes(), 20);
        assert_eq!(out.omitted_bytes(), 12);
        assert_eq!(
            out.to_lossy_string(),
            "0123\n[... 12 bytes omitted ...]\nghij"
        );
    }

    #[test]
    fn tail_rolls_over_small_pushes() {
        let chunks: Vec<[u8; 1]> = (b'a'..=b'z').map(|b| [b]).collect();
        let refs: Vec<&[u8]> = chunks.iter().map(<[u8; 1]>::as_slice).collect();
        let out = capture(OutputLimit::with_split(3, 5), &refs);
        assert_eq!(out.head(), b"abc");
        assert_eq!(out.tail(), b"vwxyz");
        assert_eq!(out.omitted_bytes(), 18);
    }

    #[test]
    fn uneven_split_and_zero_tail() {
        let out = capture(OutputLimit::with_split(4, 0), &[b"0123456789"]);
        assert_eq!(out.head(), b"0123");
        assert_eq!(out.tail(), b"");
        assert_eq!(out.omitted_bytes(), 6);

        let out = capture(OutputLimit::with_split(0, 4), &[b"0123456789"]);
        assert_eq!(out.head(), b"");
        assert_eq!(out.tail(), b"6789");
    }

    #[test]
    fn zero_limit_counts_everything() {
        let out = capture(OutputLimit::new(0), &[b"abc"]);
        assert_eq!(out.omitted_bytes(), 3);
        assert_eq!(out.to_lossy_string_with(|n| format!("<{n}>")), "<3>");
    }

    #[test]
    fn non_utf8_bytes_are_replaced_not_panicked_on() {
        let out = capture(OutputLimit::new(64), &[b"ok \xff\xfe bytes"]);
        assert_eq!(out.to_bytes(), b"ok \xff\xfe bytes");
        assert_eq!(out.to_lossy_string(), "ok \u{fffd}\u{fffd} bytes");
    }

    #[test]
    fn a_character_split_by_the_cut_is_left_out() {
        // "é" is two bytes and "€" is three. The head ends inside "é" and the
        // tail starts inside "€".
        let mut bytes = b"ab\xc3\xa9".to_vec();
        bytes.extend_from_slice(&[b'x'; 20]);
        bytes.extend_from_slice("€yz".as_bytes());
        let out = capture(OutputLimit::with_split(3, 4), &[&bytes]);
        assert_eq!(out.head(), b"ab\xc3");
        assert_eq!(out.tail(), b"\x82\xacyz");
        assert_eq!(
            out.to_lossy_string_with(|n| format!("<{n}>")),
            format!("ab<{}>yz", out.omitted_bytes() + 3)
        );
    }

    #[test]
    fn invalid_bytes_at_the_cut_are_still_shown() {
        let out = capture(OutputLimit::with_split(2, 2), &[b"a\xff----\xffb"]);
        assert_eq!(
            out.to_lossy_string_with(|n| format!("<{n}>")),
            "a\u{fffd}<4>\u{fffd}b"
        );
    }

    #[test]
    fn suffix_and_prefix_helpers() {
        assert_eq!(incomplete_suffix_len(b""), 0);
        assert_eq!(incomplete_suffix_len(b"abc"), 0);
        assert_eq!(incomplete_suffix_len(b"a\xc3"), 1);
        assert_eq!(incomplete_suffix_len(b"a\xe2\x82"), 2);
        assert_eq!(incomplete_suffix_len(b"a\xf0\x9f\x98"), 3);
        assert_eq!(incomplete_suffix_len("é".as_bytes()), 0);
        assert_eq!(incomplete_suffix_len(b"\xff"), 0);
        assert_eq!(incomplete_suffix_len(b"\x80\x80\x80\x80"), 0);
        assert_eq!(continuation_prefix_len(b"\x82\xacyz"), 2);
        assert_eq!(continuation_prefix_len(b"\x80\x80\x80\x80"), 3);
        assert_eq!(continuation_prefix_len(b"abc"), 0);
    }

    #[tokio::test]
    async fn pump_separates_or_combines_streams() {
        let (_stop_tx, stop) = oneshot::channel();
        let streams = pump(
            Some(&b"out"[..]),
            Some(&b"err"[..]),
            CaptureMode::Separate,
            OutputLimit::default(),
            stop,
        )
        .await;
        let CapturedStreams::Separate { stdout, stderr } = streams else {
            panic!("expected separate streams");
        };
        assert_eq!(stdout.to_bytes(), b"out");
        assert_eq!(stderr.to_bytes(), b"err");

        let (_stop_tx, stop) = oneshot::channel();
        let streams = pump(
            Some(&b"out"[..]),
            Some(&b"err"[..]),
            CaptureMode::Combined,
            OutputLimit::default(),
            stop,
        )
        .await;
        let CapturedStreams::Combined(both) = streams else {
            panic!("expected combined streams");
        };
        assert_eq!(both.total_bytes(), 6);
        let text = both.to_lossy_string();
        assert!(text.contains("out") && text.contains("err"), "{text}");
    }

    #[tokio::test]
    async fn pump_keeps_each_stream_up_to_its_read_failure() {
        // File::create opens a write-only handle. Chain it after the
        // successful bytes on each pipe to exercise a real read error.
        let dir = tempfile::tempdir().unwrap();
        let mut failed = tokio::fs::File::create(dir.path().join("write-only"))
            .await
            .unwrap();
        assert!(failed.read(&mut [0]).await.is_err());
        let other = failed.try_clone().await.unwrap();
        let (_stop_tx, stop) = oneshot::channel();
        let streams = pump(
            Some((&b"before stdout failure"[..]).chain(failed)),
            Some((&b"before stderr failure"[..]).chain(other)),
            CaptureMode::Separate,
            OutputLimit::default(),
            stop,
        )
        .await;
        let CapturedStreams::Separate { stdout, stderr } = streams else {
            panic!("expected separate streams");
        };
        assert_eq!(stdout.to_bytes(), b"before stdout failure");
        assert_eq!(stderr.to_bytes(), b"before stderr failure");
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "the test awaits the pump")]
    async fn pump_returns_when_stopped() {
        let (stop_tx, stop) = oneshot::channel();
        let (_writer, reader) = tokio::io::duplex(64);
        let task = tokio::spawn(pump(
            Some(reader),
            None::<&[u8]>,
            CaptureMode::Separate,
            OutputLimit::default(),
            stop,
        ));
        drop(stop_tx);
        let streams = task.await.expect("pump task");
        assert_eq!(
            streams,
            CapturedStreams::Separate {
                stdout: CapturedOutput::default(),
                stderr: CapturedOutput::default(),
            }
        );
    }
}
