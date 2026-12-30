//! Golden snapshot helpers. Owned by #92.
//!
//! Snapshot tests of lowered requests and event streams should change only
//! when behavior changes. This module removes the three usual sources of
//! churn:
//!
//! - **Key order.** [`normalize`] rebuilds every JSON object with its keys
//!   sorted, whatever order the value was built or parsed in.
//! - **Generated values.** A [`Redactor`] replaces Verona ids with stable
//!   numbered placeholders such as `[scp_1]`, and RFC 3339 timestamps with
//!   `[timestamp]`. Placeholders are numbered in order of first appearance, so
//!   a snapshot still shows which ids are the same.
//! - **Chunking.** [`coalesce_deltas`] joins runs of deltas that a provider
//!   happened to split differently, so a stream snapshot records what was
//!   said rather than how it was cut.
//!
//! [`assert_golden!`](crate::assert_golden) ties these together over
//! [`insta`]:
//!
//! ```no_run
//! use serde_json::json;
//! use verona_testkit::assert_golden;
//!
//! assert_golden!(json!({
//!     "scope": "scp_0000000000007000800000000000000a",
//!     "at": "2026-12-10T18:39:57Z",
//! }));
//! // The snapshot reads {"at": "[timestamp]", "scope": "[scp_1]"}.
//! ```
//!
//! [`Fixtures`] supplies deterministic ids and a deterministic clock, so code
//! under test produces the same values on every run even before redaction.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};
use verona_model::id::{GENERATED_ID_PREFIXES, SequentialIdGen};
use verona_provider::adapter::LoweredRequest;
use verona_provider::event::{Delta, ProviderEvent};
use verona_types::time::{Clock, Timestamp};

/// The snapshot library these helpers build on, re-exported so the
/// [`assert_golden!`](crate::assert_golden) macro works in crates that do not
/// depend on it directly.
pub use insta;

/// Snapshot a value through [`golden`] with [`insta`].
///
/// The value may be anything [`Serialize`]. It is converted to JSON, its keys
/// are sorted, and ids and timestamps are redacted with the default
/// [`Redactor`]. Name the snapshot with a string literal first, as with
/// [`insta::assert_json_snapshot!`]; otherwise insta names it after the test
/// function.
///
/// ```no_run
/// use verona_testkit::assert_golden;
///
/// assert_golden!("greeting", serde_json::json!({"text": "Hi"}));
/// ```
///
/// For a custom redactor, pass [`golden_with`]'s result to
/// [`insta::assert_json_snapshot!`] directly.
#[macro_export]
macro_rules! assert_golden {
    ($name:literal, $value:expr $(,)?) => {
        $crate::golden::snapshot_settings(stringify!($value)).bind(|| {
            $crate::golden::insta::assert_json_snapshot!($name, $crate::golden::golden(&$value))
        })
    };
    ($value:expr $(,)?) => {
        $crate::golden::snapshot_settings(stringify!($value))
            .bind(|| $crate::golden::insta::assert_json_snapshot!($crate::golden::golden(&$value)))
    };
}

/// The insta settings [`assert_golden!`](crate::assert_golden) snapshots
/// under: the current settings, with the snapshot header describing
/// `expression` instead of the macro's own expansion.
#[must_use]
pub fn snapshot_settings(expression: &str) -> insta::Settings {
    let mut settings = insta::Settings::clone_current();
    settings.set_omit_expression(true);
    settings.set_description(format!("golden({expression})"));
    settings
}

/// Serialize `value` to JSON, sort its keys, and redact it with the default
/// [`Redactor`].
///
/// # Panics
///
/// If `value` cannot be represented as JSON, such as a map with non-string
/// keys. This is a test helper, so a value that cannot be snapshotted is a
/// failed test.
#[must_use]
pub fn golden<T: Serialize + ?Sized>(value: &T) -> Value {
    golden_with(value, &Redactor::default())
}

/// Serialize `value` to JSON, sort its keys, and redact it with `redactor`.
///
/// # Panics
///
/// If `value` cannot be represented as JSON.
#[must_use]
#[expect(
    clippy::expect_used,
    reason = "a golden value is test data, so one that JSON cannot represent fails the test"
)]
pub fn golden_with<T: Serialize + ?Sized>(value: &T, redactor: &Redactor) -> Value {
    let value = serde_json::to_value(value).expect("golden value serializes to JSON");
    redactor.apply(normalize(value))
}

/// Rebuild `value` with every object's keys in sorted order, at every depth.
///
/// Arrays keep their order: in requests and event streams, order is meaning.
#[must_use]
pub fn normalize(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, normalize(value)))
                    .collect::<Map<String, Value>>(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        other => other,
    }
}

/// The placeholder that replaces a redacted timestamp.
pub const TIMESTAMP_PLACEHOLDER: &str = "[timestamp]";

/// Replaces generated values in a JSON value with stable placeholders.
///
/// The default redactor replaces:
///
/// - Every generated Verona id, whose prefix is one of
///   [`GENERATED_ID_PREFIXES`], with `[<prefix>_<n>]`, where `n` counts
///   distinct ids of that prefix from 1 in order of first appearance. The
///   same id always gets the same placeholder within one
///   [`apply`](Self::apply), so a snapshot still shows that two fields name
///   the same scope. Ids are found anywhere in a string, including inside
///   longer text.
/// - Every RFC 3339 timestamp, such as `2026-12-10T18:39:57.123Z`, with
///   [`TIMESTAMP_PLACEHOLDER`], also anywhere in a string.
///
/// [`redact_key`](Self::redact_key) adds fields whose whole value should be
/// replaced, such as a provider's response id or a numeric timestamp.
///
/// ```
/// use serde_json::json;
/// use verona_testkit::golden::Redactor;
///
/// let redacted = Redactor::default().redact_key("response_id", "[response]").apply(json!({
///     "scope": "scp_0000000000007000800000000000000a",
///     "subscope": "scp_0000000000017000800000000000000b",
///     "note": "opened by scp_0000000000007000800000000000000a",
///     "response_id": "msg_01AbC",
/// }));
/// assert_eq!(redacted, json!({
///     "scope": "[scp_1]",
///     "subscope": "[scp_2]",
///     "note": "opened by [scp_1]",
///     "response_id": "[response]",
/// }));
/// ```
#[derive(Debug, Clone)]
pub struct Redactor {
    id_prefixes: Vec<String>,
    timestamps: bool,
    keys: BTreeMap<String, String>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self {
            id_prefixes: GENERATED_ID_PREFIXES
                .iter()
                .map(|&p| p.to_owned())
                .collect(),
            timestamps: true,
            keys: BTreeMap::new(),
        }
    }
}

/// Hex digits in the text form of a generated id.
const ID_HEX_DIGITS: usize = 32;

impl Redactor {
    /// The default redactor: Verona ids and RFC 3339 timestamps.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A redactor that changes nothing, for snapshots that only need
    /// [`normalize`]. Add rules to it with the builder methods.
    #[must_use]
    pub fn none() -> Self {
        Self {
            id_prefixes: Vec::new(),
            timestamps: false,
            keys: BTreeMap::new(),
        }
    }

    /// Also redact ids written `<prefix>_<32 lowercase hex digits>`, for id
    /// types defined outside [`verona_model::id`].
    #[must_use]
    pub fn id_prefix(mut self, prefix: impl Into<String>) -> Self {
        let prefix = prefix.into();
        if !self.id_prefixes.contains(&prefix) {
            self.id_prefixes.push(prefix);
        }
        self
    }

    /// Leave timestamps as they are.
    #[must_use]
    pub fn keep_timestamps(mut self) -> Self {
        self.timestamps = false;
        self
    }

    /// Replace the whole value of every object field named `key`, at any
    /// depth, with `placeholder`. Null values are left as they are, so a
    /// snapshot still shows whether the field was set.
    #[must_use]
    pub fn redact_key(mut self, key: impl Into<String>, placeholder: impl Into<String>) -> Self {
        self.keys.insert(key.into(), placeholder.into());
        self
    }

    /// Redact `value`. Placeholders are numbered afresh for each call.
    ///
    /// Numbering follows the order ids appear in `value`, walking objects in
    /// key order, so [`normalize`] the value first (as [`golden`] does) for
    /// numbering that does not depend on how it was built.
    #[must_use]
    pub fn apply(&self, value: Value) -> Value {
        let mut ids = IdNumbering::default();
        self.walk(value, &mut ids)
    }

    fn walk(&self, value: Value, ids: &mut IdNumbering) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, value)| {
                        let value = match self.keys.get(&key) {
                            Some(placeholder) if !value.is_null() => {
                                Value::String(placeholder.clone())
                            }
                            _ => self.walk(value, ids),
                        };
                        (key, value)
                    })
                    .collect(),
            ),
            Value::Array(items) => {
                Value::Array(items.into_iter().map(|item| self.walk(item, ids)).collect())
            }
            Value::String(text) => Value::String(self.redact_str(&text, ids)),
            other => other,
        }
    }

    fn redact_str(&self, text: &str, ids: &mut IdNumbering) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        // `copied` and `at` only ever stop on ASCII bytes, so slicing there
        // stays on char boundaries.
        let mut copied = 0;
        let mut at = 0;
        while at < bytes.len() {
            let starts_token = at == 0 || !is_word_byte(bytes[at - 1]);
            let found = if starts_token {
                self.match_id(&text[at..])
                    .map(|len| (len, ids.placeholder(&text[at..at + len])))
                    .or_else(|| {
                        self.timestamps
                            .then(|| match_timestamp(&bytes[at..]))
                            .flatten()
                            .map(|len| (len, TIMESTAMP_PLACEHOLDER.to_owned()))
                    })
            } else {
                None
            };
            if let Some((len, placeholder)) = found {
                out.push_str(&text[copied..at]);
                out.push_str(&placeholder);
                at += len;
                copied = at;
            } else {
                at += 1;
                while at < bytes.len() && !text.is_char_boundary(at) {
                    at += 1;
                }
            }
        }
        out.push_str(&text[copied..]);
        out
    }

    /// The length of the id at the start of `text`, if one is there.
    fn match_id(&self, text: &str) -> Option<usize> {
        self.id_prefixes.iter().find_map(|prefix| {
            let rest = text.strip_prefix(prefix.as_str())?.strip_prefix('_')?;
            let digits = rest.as_bytes().get(..ID_HEX_DIGITS)?;
            let after = rest.as_bytes().get(ID_HEX_DIGITS).copied();
            (digits
                .iter()
                .all(|&b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                && !after.is_some_and(is_word_byte))
            .then_some(prefix.len() + 1 + ID_HEX_DIGITS)
        })
    }
}

/// Assigns numbered placeholders to ids in order of first appearance.
#[derive(Debug, Default)]
struct IdNumbering {
    seen: HashMap<String, String>,
    counts: HashMap<String, usize>,
}

impl IdNumbering {
    fn placeholder(&mut self, id: &str) -> String {
        if let Some(placeholder) = self.seen.get(id) {
            return placeholder.clone();
        }
        let prefix = id.rsplit_once('_').map_or(id, |(prefix, _)| prefix);
        let count = self.counts.entry(prefix.to_owned()).or_default();
        *count += 1;
        let placeholder = format!("[{prefix}_{count}]");
        self.seen.insert(id.to_owned(), placeholder.clone());
        placeholder
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The length of the RFC 3339 timestamp at the start of `bytes`, if one is
/// there: `YYYY-MM-DDTHH:MM:SS`, optional fractional seconds, and an optional
/// `Z` or `±HH:MM` offset.
fn match_timestamp(bytes: &[u8]) -> Option<usize> {
    const SHAPE: &[u8] = b"dddd-dd-ddTdd:dd:dd";
    let head = bytes.get(..SHAPE.len())?;
    let fits = head.iter().zip(SHAPE).all(|(&b, &shape)| match shape {
        b'd' => b.is_ascii_digit(),
        b'T' => matches!(b, b'T' | b't'),
        other => b == other,
    });
    if !fits {
        return None;
    }
    let mut len = SHAPE.len();
    if bytes.get(len) == Some(&b'.') {
        let digits = bytes[len + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits > 0 {
            len += 1 + digits;
        }
    }
    match bytes.get(len) {
        Some(b'Z' | b'z') => len += 1,
        Some(b'+' | b'-') => {
            let offset = bytes.get(len + 1..len + 6)?;
            if offset[0].is_ascii_digit()
                && offset[1].is_ascii_digit()
                && offset[2] == b':'
                && offset[3].is_ascii_digit()
                && offset[4].is_ascii_digit()
            {
                len += 6;
            }
        }
        _ => {}
    }
    (!bytes.get(len).copied().is_some_and(is_word_byte)).then_some(len)
}

/// A [`LoweredRequest`] as JSON, for snapshots.
///
/// The body is parsed as JSON when it is JSON, so its keys can be sorted and
/// its ids redacted. A body that is not JSON appears as a string, or as a
/// note of its length when it is not UTF-8 either. Headers keep their order.
/// Pass the result to [`assert_golden!`](crate::assert_golden).
#[must_use]
pub fn lowered_request_json(request: &LoweredRequest) -> Value {
    let body = serde_json::from_slice(&request.body).unwrap_or_else(|_| {
        std::str::from_utf8(&request.body).map_or_else(
            |_| Value::String(format!("[{} bytes, not UTF-8]", request.body.len())),
            |text| Value::String(text.to_owned()),
        )
    });
    serde_json::json!({
        "adapter": request.adapter,
        "model": request.model,
        "headers": request.headers,
        "body": body,
        "source_map": request.source_map,
        "transformations": request.transformations,
    })
}

/// Join runs of adjacent deltas that extend the same part of the same block.
///
/// Two [`BlockDelta`](ProviderEvent::BlockDelta)s join when they are next to
/// each other in the stream, name the same block, and append to the same
/// field: text to text, reasoning to reasoning, the same reasoning summary
/// part, signature to signature, encrypted to encrypted, or tool-argument
/// fragments to each other. Citations never join, since each is a separate
/// item. Every other event is kept as it is, in order.
///
/// The result rebuilds the same response as the input through
/// [`ResponseAccumulator`](verona_provider::event::ResponseAccumulator), so a
/// snapshot of it shows the content of the stream without the provider's
/// chunking.
///
/// ```
/// use verona_provider::event::{Delta, ProviderEvent};
/// use verona_testkit::golden::coalesce_deltas;
/// use verona_types::BlockIndex;
///
/// let text = |text: &str| ProviderEvent::BlockDelta {
///     index: BlockIndex::FIRST,
///     delta: Delta::Text { text: text.into() },
/// };
/// assert_eq!(coalesce_deltas([text("Good "), text("day")]), [text("Good day")]);
/// ```
#[must_use]
pub fn coalesce_deltas(events: impl IntoIterator<Item = ProviderEvent>) -> Vec<ProviderEvent> {
    let mut out: Vec<ProviderEvent> = Vec::new();
    for event in events {
        if let (
            Some(ProviderEvent::BlockDelta {
                index: last_index,
                delta: last,
            }),
            ProviderEvent::BlockDelta { index, delta },
        ) = (out.last_mut(), &event)
            && last_index == index
            && extend(last, delta)
        {
            continue;
        }
        out.push(event);
    }
    out
}

/// Append `next` to `last` if they extend the same field. Returns whether it
/// did.
fn extend(last: &mut Delta, next: &Delta) -> bool {
    let (into, more) = match (last, next) {
        (Delta::Text { text: into }, Delta::Text { text: more })
        | (Delta::Reasoning { text: into }, Delta::Reasoning { text: more })
        | (Delta::Signature { signature: into }, Delta::Signature { signature: more })
        | (Delta::Encrypted { data: into }, Delta::Encrypted { data: more })
        | (Delta::ToolArguments { json: into }, Delta::ToolArguments { json: more }) => {
            (into, more)
        }
        (
            Delta::ReasoningSummary {
                part: into_part,
                text: into,
            },
            Delta::ReasoningSummary { part, text: more },
        ) if *into_part == *part => (into, more),
        _ => return false,
    };
    into.push_str(more);
    true
}

/// The start of the fixture clock: 2026-01-01T00:00:00Z, in Unix
/// milliseconds.
pub const FIXTURE_EPOCH_MILLIS: u64 = 1_767_225_600_000;

/// A clock that only moves when told to, for deterministic tests.
///
/// It starts at [`FIXTURE_EPOCH_MILLIS`] unless given another start. Each
/// reading can also advance it by a fixed tick, so successive readings
/// differ the same way on every run. It takes `&self` throughout, so one
/// clock can be shared by everything under test.
///
/// It is a [`Clock`], so a session environment or a project store can take
/// it in an `Arc` directly. [`ManualClock`](verona_types::time::ManualClock)
/// is the plain settable clock for crates that do not depend on this one.
///
/// ```
/// use std::time::Duration;
/// use verona_testkit::golden::{FIXTURE_EPOCH_MILLIS, TestClock};
/// use verona_types::time::{Clock, Timestamp};
///
/// let clock = TestClock::new().with_tick(Duration::from_millis(5));
/// assert_eq!(clock.now_millis(), FIXTURE_EPOCH_MILLIS);
/// assert_eq!(clock.now(), Timestamp::from_millis(1_767_225_600_005));
/// clock.advance(Duration::from_secs(1));
/// assert_eq!(clock.peek_millis(), FIXTURE_EPOCH_MILLIS + 1_010);
/// ```
#[derive(Debug)]
pub struct TestClock {
    now_millis: AtomicU64,
    tick_millis: u64,
}

impl TestClock {
    /// A clock at [`FIXTURE_EPOCH_MILLIS`] that does not tick.
    #[must_use]
    pub const fn new() -> Self {
        Self::starting_at(FIXTURE_EPOCH_MILLIS)
    }

    /// A clock at `millis` after the Unix epoch that does not tick.
    #[must_use]
    pub const fn starting_at(millis: u64) -> Self {
        Self {
            now_millis: AtomicU64::new(millis),
            tick_millis: 0,
        }
    }

    /// Advance by `tick` after every reading. Ticks are whole milliseconds;
    /// any finer part is dropped.
    #[must_use]
    pub fn with_tick(mut self, tick: Duration) -> Self {
        self.tick_millis = duration_millis(tick);
        self
    }

    /// The current time in Unix milliseconds. The clock then advances by its
    /// tick.
    pub fn now_millis(&self) -> u64 {
        self.now_millis
            .fetch_add(self.tick_millis, Ordering::Relaxed)
    }

    /// The current time in Unix milliseconds, without ticking.
    #[must_use]
    pub fn peek_millis(&self) -> u64 {
        self.now_millis.load(Ordering::Relaxed)
    }

    /// Move the clock forward by `by`, in whole milliseconds.
    pub fn advance(&self, by: Duration) {
        self.now_millis
            .fetch_add(duration_millis(by), Ordering::Relaxed);
    }

    /// Set the clock to `millis` after the Unix epoch.
    pub fn set_millis(&self, millis: u64) {
        self.now_millis.store(millis, Ordering::Relaxed);
    }
}

impl Default for TestClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for TestClock {
    /// The current time. The clock then advances by its tick. A reading past
    /// `i64::MAX` milliseconds saturates at [`Timestamp::MAX`].
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(i64::try_from(self.now_millis()).unwrap_or(i64::MAX))
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Deterministic ids and time for one test.
///
/// Ids come from a [`SequentialIdGen`] whose timestamps start at the clock's
/// start, so ids and clock readings agree on when the test began. Two
/// `Fixtures` made the same way produce the same ids and readings in the
/// same order.
///
/// ```
/// use verona_model::id::{IdGen, ScopeId};
/// use verona_testkit::golden::Fixtures;
///
/// let first: ScopeId = Fixtures::new().ids.next_id();
/// let again: ScopeId = Fixtures::new().ids.next_id();
/// assert_eq!(first, again);
/// ```
#[derive(Debug)]
pub struct Fixtures {
    /// The id source.
    pub ids: SequentialIdGen,
    /// The clock.
    pub clock: TestClock,
}

impl Fixtures {
    /// Fixtures starting at [`FIXTURE_EPOCH_MILLIS`], with a clock that does
    /// not tick.
    #[must_use]
    pub const fn new() -> Self {
        Self::starting_at(FIXTURE_EPOCH_MILLIS)
    }

    /// Fixtures starting at `millis` after the Unix epoch.
    #[must_use]
    pub const fn starting_at(millis: u64) -> Self {
        Self {
            ids: SequentialIdGen::starting_at(millis),
            clock: TestClock::starting_at(millis),
        }
    }
}

impl Default for Fixtures {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use verona_content::block::{ContentBlock, ReasoningBlock, ToolCallBlock};
    use verona_model::id::{
        AttemptId, CommandId, EventId, ExportId, GrantId, IdGen, NoteId, ProtocolGroupId, ScopeId,
        SessionId, WorkspaceRefId,
    };
    use verona_provider::adapter::{AdapterInfo, Change, SourceMap, Transformation};
    use verona_provider::event::{ResponseAccumulator, StopReason, Usage};
    use verona_provider::request::RequestSourceRef;
    use verona_types::{BilledTokens, BlockIndex, SummaryPartIndex};

    fn text(index: u32, text: &str) -> ProviderEvent {
        ProviderEvent::BlockDelta {
            index: BlockIndex::new(index),
            delta: Delta::Text { text: text.into() },
        }
    }

    fn args(index: u32, json: &str) -> ProviderEvent {
        ProviderEvent::BlockDelta {
            index: BlockIndex::new(index),
            delta: Delta::ToolArguments { json: json.into() },
        }
    }

    fn summary(part: u32, text: &str) -> ProviderEvent {
        ProviderEvent::BlockDelta {
            index: BlockIndex::FIRST,
            delta: Delta::ReasoningSummary {
                part: SummaryPartIndex::new(part),
                text: text.into(),
            },
        }
    }

    fn start(index: u32, block: impl Into<ContentBlock>) -> ProviderEvent {
        ProviderEvent::BlockStart {
            index: BlockIndex::new(index),
            block: block.into(),
        }
    }

    fn stop(index: u32) -> ProviderEvent {
        ProviderEvent::BlockStop {
            index: BlockIndex::new(index),
        }
    }

    /// A tool-using response, split into chunks of at most `chunk` bytes.
    fn chunked_stream(chunk: usize) -> Vec<ProviderEvent> {
        let split = |text: &str| -> Vec<String> {
            text.as_bytes()
                .chunks(chunk)
                .map(|piece| String::from_utf8(piece.to_vec()).expect("ASCII fixture"))
                .collect()
        };
        let mut events = vec![
            ProviderEvent::ResponseStart {
                response_id: Some("msg_01XYZ".into()),
                model: Some("claude-opus-5-5".into()),
            },
            start(0, ReasoningBlock::default()),
        ];
        events.extend(split("Check the file first.").into_iter().map(|piece| {
            ProviderEvent::BlockDelta {
                index: BlockIndex::FIRST,
                delta: Delta::Reasoning { text: piece },
            }
        }));
        events.push(stop(0));
        events.push(start(1, ContentBlock::text("")));
        events.extend(split("Reading it now.").iter().map(|piece| text(1, piece)));
        events.push(stop(1));
        events.push(start(2, ToolCallBlock::new("toolu_1", "read", json!({}))));
        events.extend(
            split(r#"{"path": "src/lib.rs", "limit": 40}"#)
                .iter()
                .map(|piece| args(2, piece)),
        );
        events.push(stop(2));
        events.push(ProviderEvent::Usage(Usage {
            input_tokens: Some(BilledTokens::new(812)),
            output_tokens: Some(BilledTokens::new(37)),
            ..Usage::default()
        }));
        events.push(ProviderEvent::Stop {
            reason: StopReason::ToolUse,
        });
        events
    }

    fn accumulate(events: &[ProviderEvent]) -> verona_provider::event::DecodedResponse {
        let mut accumulator = ResponseAccumulator::new();
        for event in events {
            accumulator.apply(event).expect("valid event");
        }
        accumulator.finish()
    }

    #[test]
    fn event_stream_snapshot() {
        let events = coalesce_deltas(chunked_stream(4));
        assert_golden!(events);
    }

    #[test]
    fn chunking_does_not_change_the_coalesced_stream() {
        let coarse = coalesce_deltas(chunked_stream(1_000));
        for chunk in [1, 3, 7] {
            let fine = chunked_stream(chunk);
            assert!(fine.len() > coarse.len());
            let coalesced = coalesce_deltas(fine.clone());
            assert_eq!(coalesced, coarse);
            assert_eq!(accumulate(&coalesced), accumulate(&fine));
        }
    }

    #[test]
    fn only_adjacent_deltas_of_one_field_join() {
        let citation = ProviderEvent::BlockDelta {
            index: BlockIndex::FIRST,
            delta: Delta::Citation {
                citation: verona_content::block::Citation {
                    target: verona_content::block::CitationTarget::Url {
                        url: "https://example.com/".into(),
                    },
                    cited_text: None,
                    title: None,
                    native: None,
                },
            },
        };
        let events = vec![
            text(0, "a"),
            text(1, "b"),
            text(0, "c"),
            text(0, "d"),
            citation.clone(),
            citation.clone(),
            text(0, "e"),
            summary(0, "f"),
            summary(0, "g"),
            summary(1, "h"),
            stop(0),
            text(0, "i"),
        ];
        assert_eq!(
            coalesce_deltas(events),
            [
                text(0, "a"),
                text(1, "b"),
                text(0, "cd"),
                citation.clone(),
                citation,
                text(0, "e"),
                summary(0, "fg"),
                summary(1, "h"),
                stop(0),
                text(0, "i"),
            ]
        );
    }

    #[test]
    fn lowered_request_snapshot() {
        let fixtures = Fixtures::new();
        let session: SessionId = fixtures.ids.next_id();
        let scope: ScopeId = fixtures.ids.next_id();
        // Keys out of order, as an adapter might write them.
        let body = format!(
            r#"{{"model":"claude-opus-5-5","max_tokens":1024,"metadata":{{"user_id":"{session}","scope":"{scope}","sent_at":"2026-01-01T00:00:00.250Z"}},"messages":[{{"role":"user","content":[{{"type":"text","text":"Summarize {scope}."}}]}}],"system":"You are terse."}}"#
        );
        let mut source_map = SourceMap::new();
        source_map.push("/system", RequestSourceRef::new("sys-1"), None);
        source_map.push(
            "/messages/0/content/0",
            RequestSourceRef::new("entry-1"),
            Some(0),
        );
        let mut request = LoweredRequest::new(
            AdapterInfo::new("anthropic", "0.1.0"),
            "claude-opus-5-5".into(),
            body,
            source_map,
        );
        request
            .headers
            .push(("anthropic-version".into(), "2023-06-01".into()));
        request.transformations.push(Transformation {
            source: RequestSourceRef::new("entry-2"),
            block: Some(1),
            change: Change::Omitted {
                reason: "image input is not supported".into(),
            },
        });
        assert_golden!(lowered_request_json(&request));
    }

    #[test]
    fn non_json_bodies_are_kept() {
        let request = |body: Vec<u8>| {
            lowered_request_json(&LoweredRequest::new(
                AdapterInfo::new("test", "0"),
                "m".into(),
                body,
                SourceMap::new(),
            ))["body"]
                .clone()
        };
        assert_eq!(request(b"a=1&b=2".to_vec()), json!("a=1&b=2"));
        assert_eq!(request(vec![0xff, 0xfe]), json!("[2 bytes, not UTF-8]"));
    }

    #[test]
    fn normalize_sorts_keys_at_every_depth() {
        let value: Value =
            serde_json::from_str(r#"{"b": {"z": 1, "a": [{"y": 2, "x": 3}]}, "a": null}"#)
                .expect("valid JSON");
        assert_eq!(
            serde_json::to_string(&normalize(value)).expect("serialize"),
            r#"{"a":null,"b":{"a":[{"x":3,"y":2}],"z":1}}"#
        );
    }

    #[test]
    fn ids_get_stable_numbered_placeholders() {
        let fixtures = Fixtures::new();
        let scope_a: ScopeId = fixtures.ids.next_id();
        let scope_b: ScopeId = fixtures.ids.next_id();
        let attempt: AttemptId = fixtures.ids.next_id();
        let redacted = golden(&json!({
            "a": scope_a,
            "b": [scope_b, scope_a],
            "c": attempt,
            "d": format!("{scope_b} -> {attempt}."),
        }));
        assert_eq!(
            redacted,
            json!({
                "a": "[scp_1]",
                "b": ["[scp_2]", "[scp_1]"],
                "c": "[att_1]",
                "d": "[scp_2] -> [att_1].",
            })
        );
    }

    #[test]
    fn every_generated_id_prefix_is_redacted() {
        let redactor = Redactor::default();
        assert_eq!(redactor.id_prefixes, GENERATED_ID_PREFIXES);

        let hex = "0000000000007000800000000000000a";
        let ids: Vec<Value> = GENERATED_ID_PREFIXES
            .iter()
            .map(|prefix| json!([format!("{prefix}_{hex}"), format!("(see {prefix}_{hex})")]))
            .collect();
        let placeholders: Vec<Value> = GENERATED_ID_PREFIXES
            .iter()
            .map(|prefix| json!([format!("[{prefix}_1]"), format!("(see [{prefix}_1])")]))
            .collect();
        assert_eq!(
            redactor.apply(Value::Array(ids)),
            Value::Array(placeholders)
        );
    }

    #[test]
    fn ids_added_by_353_are_redacted() {
        let fixtures = Fixtures::new();
        let note: NoteId = fixtures.ids.next_id();
        let grant: GrantId = fixtures.ids.next_id();
        let command: CommandId = fixtures.ids.next_id();
        let group: ProtocolGroupId = fixtures.ids.next_id();
        let workspace: WorkspaceRefId = fixtures.ids.next_id();
        let export: ExportId = fixtures.ids.next_id();
        let redacted = golden(&json!({
            "command": command,
            "export": export,
            "grant": grant,
            "group": group,
            "note": format!("{note} on {workspace}"),
        }));
        assert_eq!(
            redacted,
            json!({
                "command": "[cmd_1]",
                "export": "[exp_1]",
                "grant": "[grt_1]",
                "group": "[pgr_1]",
                "note": "[nte_1] on [wsr_1]",
            })
        );
    }

    #[test]
    fn near_miss_ids_are_left_alone() {
        let hex = "0000000000007000800000000000000a";
        for text in [
            // Unknown prefix.
            format!("xyz_{hex}"),
            // Too short, too long, or not lowercase hex.
            format!("scp_{}", &hex[1..]),
            format!("scp_{hex}0"),
            format!("scp_{}", hex.to_uppercase()),
            // Part of a longer word.
            format!("ascp_{hex}"),
            format!("scp_{hex}_x"),
        ] {
            assert_eq!(Redactor::new().apply(json!(text)), json!(text), "{text}");
        }
        assert_eq!(
            Redactor::new()
                .id_prefix("xyz")
                .apply(json!(format!("é xyz_{hex}"))),
            json!("é [xyz_1]")
        );
    }

    #[test]
    fn timestamps_are_redacted() {
        let redactor = Redactor::new();
        for (input, expected) in [
            ("2026-12-10T18:39:57Z", "[timestamp]"),
            ("at 2026-12-10T18:39:57.123456+01:00.", "at [timestamp]."),
            ("2026-12-10t18:39:57", "[timestamp]"),
            (
                "2026-12-10T18:39:57-05:00 and 2026-12-11T00:00:00Z",
                "[timestamp] and [timestamp]",
            ),
            // Not timestamps.
            ("2026-12-10", "2026-12-10"),
            ("12026-12-10T18:39:57Z", "12026-12-10T18:39:57Z"),
            ("2026-12-10T18:39:57Zulu", "2026-12-10T18:39:57Zulu"),
        ] {
            assert_eq!(redactor.apply(json!(input)), json!(expected), "{input}");
        }
        assert_eq!(
            Redactor::new()
                .keep_timestamps()
                .apply(json!("2026-12-10T18:39:57Z")),
            json!("2026-12-10T18:39:57Z")
        );
    }

    #[test]
    fn keys_are_redacted_at_any_depth() {
        let redactor = Redactor::none().redact_key("created", "[created]");
        assert_eq!(
            redactor.apply(json!({
                "created": 1_765_391_997,
                "inner": [{"created": "yesterday"}, {"created": null}],
                "scope": "scp_0000000000007000800000000000000a",
            })),
            json!({
                "created": "[created]",
                "inner": [{"created": "[created]"}, {"created": null}],
                "scope": "scp_0000000000007000800000000000000a",
            })
        );
    }

    #[test]
    fn fixtures_are_deterministic() {
        let ids = |fixtures: &Fixtures| -> Vec<SessionId> {
            (0..3).map(|_| fixtures.ids.next_id()).collect()
        };
        let first = Fixtures::new();
        let second = Fixtures::default();
        assert_eq!(ids(&first), ids(&second));

        let id: EventId = Fixtures::new().ids.next_id();
        let id_millis = id.as_uuid().get_timestamp().map(|ts| {
            let (secs, nanos) = ts.to_unix();
            secs * 1_000 + u64::from(nanos) / 1_000_000
        });
        assert_eq!(id_millis, Some(FIXTURE_EPOCH_MILLIS));

        let clock = TestClock::starting_at(1_000).with_tick(Duration::from_millis(10));
        assert_eq!(clock.now(), Timestamp::from_millis(1_000));
        assert_eq!(clock.now_millis(), 1_010);
        assert_eq!(clock.peek_millis(), 1_020);
        clock.advance(Duration::from_micros(2_500));
        assert_eq!(clock.peek_millis(), 1_022);
        clock.set_millis(5);
        assert_eq!(clock.now_millis(), 5);
        assert_eq!(TestClock::default().peek_millis(), FIXTURE_EPOCH_MILLIS);
        assert_eq!(TestClock::starting_at(u64::MAX).now(), Timestamp::MAX);
        let shared: std::sync::Arc<dyn Clock> = std::sync::Arc::new(TestClock::new());
        assert_eq!(
            shared.now().as_millis(),
            i64::try_from(FIXTURE_EPOCH_MILLIS).unwrap()
        );
    }
}
