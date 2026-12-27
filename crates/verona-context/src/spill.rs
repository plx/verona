//! Owned by #89: Output management: truncate and spill large tool results.
//!
//! A tool can return far more text than is worth putting in front of the
//! model: a build log, a long file, a recursive listing. The [`Spiller`]
//! keeps such output out of context while leaving the model a way to get
//! the rest:
//!
//! 1. Text within the [`SpillLimits`] for the tool passes through unchanged.
//! 2. Text over either limit, in bytes or in estimated tokens, is stored
//!    whole in the [object store](verona_store::objects) as a UTF-8 text
//!    object.
//! 3. The model sees the head and the tail of the text, with a marker in
//!    place of the elided middle. The marker names a
//!    [`SpillHandle`](verona_types::SpillHandle) and the elided line range.
//! 4. The caller gets a [`TruncationRecord`] with the original, kept,
//!    elided and output sizes, so the truncation is never silent.
//!
//! The handle resolves to the full text through [`Spiller::resolve`], or a
//! page at a time through [`Spiller::read`]. Pages are bounded by the
//! default limits, so reading more cannot flood the context either.
//!
//! The output the model sees (head, marker and tail together) stays within
//! the byte limit exactly, as long as the limit has room for the marker;
//! when it does not, the model sees the marker alone. It stays within the
//! token limit on the same terms, provided the estimator counts a
//! concatenation as no more than the sum of its parts, which holds for the
//! heuristic estimator.
//!
//! ```
//! use std::sync::Arc;
//!
//! use verona_context::spill::{SpillLimits, SpillPolicy, Spiller};
//! use verona_store::objects::MemoryObjectStore;
//! use verona_tokens::heuristic::HeuristicEstimator;
//! use verona_types::{BaselineTokens, ByteSize};
//!
//! let policy = SpillPolicy::new(SpillLimits::new(ByteSize::new(600), BaselineTokens::new(1_000)));
//! let spiller = Spiller::new(
//!     Arc::new(MemoryObjectStore::new()),
//!     Arc::new(HeuristicEstimator::new()),
//!     policy,
//! );
//!
//! let log: String = (1..=100).map(|n| format!("line {n}\n")).collect();
//! let spilled = spiller.spill_text("shell", &log).unwrap().expect("over the limit");
//! assert!(spilled.text.len() <= 600);
//! assert!(spilled.text.starts_with("line 1\n"));
//! assert!(spilled.text.ends_with("line 100\n"));
//! assert_eq!(spiller.resolve(&spilled.record.handle).unwrap(), log);
//!
//! assert!(spiller.spill_text("shell", "short").unwrap().is_none());
//! ```

mod evidence;
pub use evidence::{EvidenceError, EvidenceLimits};

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_tokens::estimator::{TokenEstimator, fit_suffix, fit_to_budget};
use verona_tools::result::{ToolContent, ToolResult};
use verona_types::{BaselineTokens, ByteSize, LineNumber, LineRange, MediaType, ZeroLineNumber};

/// When a tool's text output is truncated, and how the kept part is split.
///
/// Output over `max_bytes` or over `max_tokens` is truncated. The truncated
/// output, marker included, is kept within both limits. `head_percent` is
/// the share of the kept budget given to the head; the rest goes to the
/// tail. Values over 100 count as 100.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SpillLimits {
    /// The most bytes of text the model sees.
    pub max_bytes: ByteSize,
    /// The most estimated tokens of text the model sees.
    pub max_tokens: BaselineTokens,
    /// The percentage of the kept budget that goes to the head.
    pub head_percent: u8,
}

impl SpillLimits {
    /// The default limits: 32 KiB, 8,000 tokens, split evenly between the
    /// head and the tail.
    pub const DEFAULT: Self = Self {
        max_bytes: ByteSize::from_kib(32),
        max_tokens: BaselineTokens::new(8_000),
        head_percent: 50,
    };

    /// Limits that never truncate, for tools whose output must reach the
    /// model whole.
    pub const UNLIMITED: Self = Self {
        max_bytes: ByteSize::new(u64::MAX),
        max_tokens: BaselineTokens::new(u64::MAX),
        head_percent: 50,
    };

    /// Limits of `max_bytes` and `max_tokens`, split evenly between the head
    /// and the tail.
    #[must_use]
    pub const fn new(max_bytes: ByteSize, max_tokens: BaselineTokens) -> Self {
        Self {
            max_bytes,
            max_tokens,
            head_percent: 50,
        }
    }

    /// Sets the share of the kept budget that goes to the head, in percent.
    #[must_use]
    pub const fn with_head_percent(mut self, head_percent: u8) -> Self {
        self.head_percent = head_percent;
        self
    }

    /// Whether output of this size is over either limit.
    #[must_use]
    pub const fn exceeded_by(&self, bytes: u64, tokens: BaselineTokens) -> bool {
        bytes > self.max_bytes.get() || tokens.get() > self.max_tokens.get()
    }
}

impl Default for SpillLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Default limits plus per-tool overrides.
///
/// ```
/// use verona_context::spill::{SpillLimits, SpillPolicy};
/// use verona_types::{BaselineTokens, ByteSize};
///
/// let limits = SpillLimits::new(ByteSize::from_kib(64), BaselineTokens::new(16_000));
/// let policy = SpillPolicy::default().with_override("read_file", limits);
/// assert_eq!(policy.limits_for("read_file").max_tokens, BaselineTokens::new(16_000));
/// assert_eq!(policy.limits_for("shell"), SpillLimits::DEFAULT);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillPolicy {
    /// The limits for every tool without an override. Pages read through
    /// [`Spiller::read`] are bounded by these too.
    pub default: SpillLimits,
    /// Limits for particular tools, by tool name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, SpillLimits>,
}

impl SpillPolicy {
    /// A policy with `default` limits and no overrides.
    #[must_use]
    pub const fn new(default: SpillLimits) -> Self {
        Self {
            default,
            overrides: BTreeMap::new(),
        }
    }

    /// Sets the limits for one tool, replacing any earlier override.
    #[must_use]
    pub fn with_override(mut self, tool: impl Into<String>, limits: SpillLimits) -> Self {
        self.overrides.insert(tool.into(), limits);
        self
    }

    /// The limits that apply to `tool`.
    #[must_use]
    pub fn limits_for(&self, tool: &str) -> SpillLimits {
        self.overrides.get(tool).copied().unwrap_or(self.default)
    }
}

/// The size of a piece of text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextSize {
    /// Length in bytes.
    pub bytes: u64,
    /// Estimated tokens.
    pub tokens: BaselineTokens,
    /// Lines, counting a final line without a newline. A piece that starts
    /// or ends partway through a line counts that line.
    pub lines: u64,
}

impl TextSize {
    /// Measures `text` with `estimator`.
    #[must_use]
    pub fn measure(text: &str, estimator: &(impl TokenEstimator + ?Sized)) -> Self {
        Self {
            bytes: ByteSize::from_len(text.len()).get(),
            tokens: estimator.count_text(text).tokens,
            lines: line_count(text),
        }
    }
}

/// What a truncation did, for the journal and the client.
///
/// `kept` is the original text the model still sees, head and tail
/// together; `elided` is the middle it does not; the two add up to
/// `original` in bytes. `output` is what the model sees, marker included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationRecord {
    /// The tool whose output was truncated.
    pub tool: String,
    /// Where the full output is stored.
    pub handle: verona_types::SpillHandle,
    /// The limits that applied.
    pub limits: SpillLimits,
    /// The full output.
    pub original: TextSize,
    /// The head and tail together.
    pub kept: TextSize,
    /// The middle that was left out.
    pub elided: TextSize,
    /// The text the model sees, marker included.
    pub output: TextSize,
    /// Bytes kept from the start of the original.
    pub head_bytes: u64,
    /// Bytes kept from the end of the original.
    pub tail_bytes: u64,
    /// The lines that were left out. They serialize as two integers of this
    /// record, `first_elided_line` and `last_elided_line`.
    #[serde(flatten)]
    pub elided_lines: ElidedLines,
}

/// The lines that a truncation left out.
///
/// The record and the marker write them as a first and a last line. For an
/// empty middle the last line is one less than the first, so it can be 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ElidedLineFields", into = "ElidedLineFields")]
pub enum ElidedLines {
    /// The elided middle holds text from each of these lines.
    Lines(LineRange),
    /// The elided middle is empty.
    Empty {
        /// The line that the tail starts on, right after the head.
        at: LineNumber,
    },
}

impl ElidedLines {
    /// The lines from `first` to `last`, or none when `last` is before
    /// `first`.
    fn between(first: LineNumber, last: u64) -> Self {
        LineNumber::new(last)
            .ok()
            .and_then(|last| LineRange::new(first, last).ok())
            // Both errors mean a last line before the first, which is how the
            // record and the marker write an empty middle.
            .map_or(Self::Empty { at: first }, Self::Lines)
    }
}

/// The two numbers that the record and the marker write for [`ElidedLines`].
#[derive(Serialize, Deserialize)]
struct ElidedLineFields {
    first_elided_line: LineNumber,
    last_elided_line: u64,
}

impl From<ElidedLines> for ElidedLineFields {
    fn from(lines: ElidedLines) -> Self {
        let (first, last) = match lines {
            ElidedLines::Lines(lines) => (lines.start(), lines.end().get()),
            ElidedLines::Empty { at } => (at, at.get() - 1),
        };
        Self {
            first_elided_line: first,
            last_elided_line: last,
        }
    }
}

impl TryFrom<ElidedLineFields> for ElidedLines {
    type Error = ReversedElidedLines;

    fn try_from(fields: ElidedLineFields) -> Result<Self, Self::Error> {
        let ElidedLineFields {
            first_elided_line: first,
            last_elided_line: last,
        } = fields;
        if last < first.get() - 1 {
            return Err(ReversedElidedLines { first, last });
        }
        Ok(Self::between(first, last))
    }
}

/// The error for a recorded truncation whose last elided line is more than
/// one line before its first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("elided lines cannot start at line {first} and end at line {last}")]
struct ReversedElidedLines {
    first: LineNumber,
    last: u64,
}

/// Truncated text and the record of what was left out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spilled {
    /// The head, the marker and the tail, for the model.
    pub text: String,
    /// What the truncation did.
    pub record: TruncationRecord,
}

/// A tool result after output management, with the record of any
/// truncation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpilledResult {
    /// The result to give the model.
    pub result: ToolResult,
    /// What was truncated, or `None` if the result passed through unchanged.
    pub record: Option<TruncationRecord>,
}

/// Which part of spilled output to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum ReadWindow {
    /// Whole lines.
    Lines {
        /// The first line to read. It serializes as a plain integer, and
        /// deserializing reads 0 as line 1, as it always has.
        #[serde(deserialize_with = "zero_is_first_line")]
        start: LineNumber,
        /// How many lines to read: a count, not a line number.
        count: u64,
    },
    /// A byte range. The start rounds down and the end rounds up to UTF-8
    /// character boundaries. Continue at the returned [`SpillPage::offset`]
    /// plus the byte length of the page's text.
    Bytes {
        /// The first byte to read.
        offset: u64,
        /// How many bytes to read.
        len: u64,
    },
}

/// A page of spilled output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillPage {
    /// The output this page comes from.
    pub handle: verona_types::SpillHandle,
    /// The page's text.
    pub text: String,
    /// The byte offset of `text` in the full output.
    pub offset: u64,
    /// The line the page starts on, or `None` for an empty page. It
    /// serializes as a plain integer, 0 when absent.
    #[serde(with = "zero_is_none")]
    pub first_line: Option<LineNumber>,
    /// The line the page ends on, or `None` for an empty page. It
    /// serializes as a plain integer, 0 when absent.
    #[serde(with = "zero_is_none")]
    pub last_line: Option<LineNumber>,
    /// The size of the full output.
    pub total: TextSize,
    /// Whether the page stops short of the window asked for, because of the
    /// page limits.
    pub cut_short: bool,
}

/// Reads a [`ReadWindow`]'s first line, where 0 has always meant line 1.
fn zero_is_first_line<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LineNumber, D::Error> {
    match LineNumber::new(u64::deserialize(deserializer)?) {
        Ok(line) => Ok(line),
        Err(ZeroLineNumber) => Ok(LineNumber::FIRST),
    }
}

/// The serialized form of a [`SpillPage`] line, which writes and reads 0 for
/// an empty page's absent line.
mod zero_is_none {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use verona_types::{LineNumber, ZeroLineNumber};

    #[expect(
        clippy::ref_option,
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's `with` passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        line: &Option<LineNumber>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        line.map_or(0, LineNumber::get).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<LineNumber>, D::Error> {
        match LineNumber::new(u64::deserialize(deserializer)?) {
            Ok(line) => Ok(Some(line)),
            Err(ZeroLineNumber) => Ok(None),
        }
    }
}

/// Why spilling or reading spilled output failed.
#[derive(Debug, thiserror::Error)]
pub enum SpillError {
    /// The object store failed, or has no object for the handle.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// The object behind the handle is not UTF-8 text.
    #[error("{0} is not UTF-8 text")]
    NotText(verona_types::SpillHandle),
}

/// Truncates large tool output and spills the full text to the object
/// store. See the [module documentation](self).
#[derive(Clone)]
pub struct Spiller {
    store: Arc<dyn ObjectStore>,
    estimator: Arc<dyn TokenEstimator>,
    policy: SpillPolicy,
}

impl fmt::Debug for Spiller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spiller")
            .field("estimator", &self.estimator)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl Spiller {
    /// A spiller that stores in `store`, counts with `estimator`, and
    /// applies `policy`.
    #[must_use]
    pub fn new(
        store: Arc<dyn ObjectStore>,
        estimator: Arc<dyn TokenEstimator>,
        policy: SpillPolicy,
    ) -> Self {
        Self {
            store,
            estimator,
            policy,
        }
    }

    /// The policy in force.
    #[must_use]
    pub const fn policy(&self) -> &SpillPolicy {
        &self.policy
    }

    /// Truncates `text` from `tool` if it is over the tool's limits.
    ///
    /// Returns `None` when the text is within the limits, and nothing is
    /// stored. Otherwise stores the full text and returns the head, marker
    /// and tail with the record.
    ///
    /// # Errors
    ///
    /// Returns [`SpillError::Store`] if the object store fails to write.
    pub fn spill_text(&self, tool: &str, text: &str) -> Result<Option<Spilled>, SpillError> {
        let limits = self.policy.limits_for(tool);
        let original = TextSize::measure(text, &*self.estimator);
        if !limits.exceeded_by(original.bytes, original.tokens) {
            return Ok(None);
        }
        let digest = self
            .store
            .put(&MediaType::TEXT_UTF8, text.as_bytes())?
            .meta
            .digest;
        let handle = verona_types::SpillHandle::from_digest(digest);
        Ok(Some(self.truncate(tool, text, handle, limits, original)))
    }

    /// Applies [`spill_text`](Self::spill_text) to the text of a tool
    /// result.
    ///
    /// The text blocks are measured as one text, joined by newlines as in
    /// [`ToolResult::joined_text`]. If that text is over the limits, the
    /// text blocks are replaced by one block of truncated text, placed where
    /// the first text block was. Other blocks, the structured value, the
    /// client rendering and the error flag are left as they are.
    ///
    /// # Errors
    ///
    /// Returns [`SpillError::Store`] if the object store fails to write.
    pub fn spill_result(
        &self,
        tool: &str,
        result: ToolResult,
    ) -> Result<SpilledResult, SpillError> {
        let Some(spilled) = self.spill_text(tool, &result.joined_text())? else {
            return Ok(SpilledResult {
                result,
                record: None,
            });
        };
        let mut result = result;
        let mut truncated = Some(ToolContent::text(spilled.text));
        result.content = std::mem::take(&mut result.content)
            .into_iter()
            .filter_map(|block| match block.as_text() {
                Some(_) => truncated.take(),
                None => Some(block),
            })
            .collect();
        Ok(SpilledResult {
            result,
            record: Some(spilled.record),
        })
    }

    /// The full output behind `handle`.
    ///
    /// # Errors
    ///
    /// Returns [`SpillError::Store`] if the store has no such object or
    /// fails to read it, or [`SpillError::NotText`] if the object is not
    /// UTF-8 text.
    pub fn resolve(&self, handle: &verona_types::SpillHandle) -> Result<String, SpillError> {
        let object = self.store.get(&handle.digest())?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the UTF-8 error holds the whole output, and adds only the position of the first bad byte"
        )]
        String::from_utf8(object.bytes).map_err(|_| SpillError::NotText(*handle))
    }

    /// Reads a window of the output behind `handle`.
    ///
    /// The page holds at most the default limits' bytes and tokens; if the
    /// window asks for more, the page stops early and is marked
    /// [`cut_short`](SpillPage::cut_short). A page always makes progress: a
    /// window that starts inside the output returns at least one character.
    ///
    /// # Errors
    ///
    /// As for [`resolve`](Self::resolve).
    pub fn read(
        &self,
        handle: &verona_types::SpillHandle,
        window: ReadWindow,
    ) -> Result<SpillPage, SpillError> {
        let full = self.resolve(handle)?;
        let total = TextSize::measure(&full, &*self.estimator);
        let (start, wanted_end) = window_bounds(&full, window);

        let limits = self.policy.default;
        let byte_cap = limits.max_bytes.to_usize().unwrap_or(usize::MAX);
        let mut end = full.floor_char_boundary(wanted_end.min(start.saturating_add(byte_cap)));
        let budget = limits.max_tokens;
        end = fit_to_budget(&*self.estimator, &full[start..end], budget).len() + start;
        if end == start && start < wanted_end {
            end = full.ceil_char_boundary(start + 1);
        }

        let text = &full[start..end];
        let (first_line, last_line) = if text.is_empty() {
            (None, None)
        } else {
            let first = LineNumber::FIRST.saturating_add(newlines(&full[..start]));
            // A non-empty text has at least one line.
            let last = first.saturating_add(line_count(text) - 1);
            (Some(first), Some(last))
        };
        Ok(SpillPage {
            handle: *handle,
            text: text.to_owned(),
            offset: ByteSize::from_len(start).get(),
            first_line,
            last_line,
            total,
            cut_short: end < wanted_end,
        })
    }

    fn truncate(
        &self,
        tool: &str,
        text: &str,
        handle: verona_types::SpillHandle,
        limits: SpillLimits,
        original: TextSize,
    ) -> Spilled {
        let estimator = &*self.estimator;

        // Reserve room for the largest marker this text could need: every
        // number in it is at most the original's.
        let last_line = ElidedLines::between(
            LineNumber::FIRST.saturating_add(original.lines.saturating_sub(1)),
            original.lines,
        );
        let reserve = framed_marker(&handle, original, last_line, original);
        let reserve_size = TextSize::measure(&reserve, estimator);
        let budget_bytes = limits.max_bytes.get().saturating_sub(reserve_size.bytes);
        let budget_tokens = limits.max_tokens.saturating_sub(reserve_size.tokens);
        let head_percent = limits.head_percent.min(100);
        let head_bytes = percent_of(budget_bytes, head_percent);
        let head_tokens = BaselineTokens::new(percent_of(budget_tokens.get(), head_percent));
        let tail_bytes = budget_bytes - head_bytes;
        let tail_tokens = budget_tokens.saturating_sub(head_tokens);

        // The head: a prefix within its byte and token budgets, ending on a
        // line break when one falls in its second half.
        let head_cap = text.floor_char_boundary(
            ByteSize::new(head_bytes)
                .to_usize()
                .unwrap_or(usize::MAX)
                .min(text.len()),
        );
        let mut head = fit_to_budget(estimator, &text[..head_cap], head_tokens);
        if !head.is_empty()
            && !head.ends_with('\n')
            && let Some(newline) = head.rfind('\n')
            && newline + 1 >= head.len() / 2
        {
            head = &head[..=newline];
        }
        let head_end = head.len();

        // The tail: a suffix within its budgets, starting after a line break
        // when one falls in its first half, and never overlapping the head.
        let tail_cap = text.ceil_char_boundary(
            text.len()
                .saturating_sub(ByteSize::new(tail_bytes).to_usize().unwrap_or(usize::MAX)),
        );
        let mut tail_start = tail_cap.max(head_end);
        tail_start +=
            text.len() - tail_start - fit_suffix(estimator, &text[tail_start..], tail_tokens).len();
        let tail = &text[tail_start..];
        if tail_start > head_end
            && !text[..tail_start].ends_with('\n')
            && let Some(newline) = tail.find('\n')
            && newline < tail.len() / 2
        {
            tail_start += newline + 1;
        }
        let tail = &text[tail_start..];
        let middle = &text[head_end..tail_start];

        let whole_lines = newlines(head);
        let elided_lines = ElidedLines::between(
            LineNumber::FIRST.saturating_add(whole_lines),
            whole_lines + line_count(middle),
        );
        let elided = TextSize::measure(middle, estimator);
        let marker = framed_marker(&handle, elided, elided_lines, original);
        let marker = if head.is_empty() || head.ends_with('\n') {
            marker.strip_prefix('\n').unwrap_or(&marker).to_owned()
        } else {
            marker
        };
        let output = format!("{head}{marker}{tail}");

        let mut kept_text = String::with_capacity(head.len() + tail.len());
        kept_text.push_str(head);
        kept_text.push_str(tail);
        let mut kept = TextSize::measure(&kept_text, estimator);
        kept.lines = line_count(head) + line_count(tail);

        let record = TruncationRecord {
            tool: tool.to_owned(),
            handle,
            limits,
            original,
            kept,
            elided,
            output: TextSize::measure(&output, estimator),
            head_bytes: ByteSize::from_len(head.len()).get(),
            tail_bytes: ByteSize::from_len(tail.len()).get(),
            elided_lines,
        };
        Spilled {
            text: output,
            record,
        }
    }
}

/// The marker that stands in for the elided middle, on its own line: a
/// newline before it (dropped when the head already ends a line) and one
/// after it.
fn framed_marker(
    handle: &verona_types::SpillHandle,
    elided: TextSize,
    lines: ElidedLines,
    original: TextSize,
) -> String {
    let ElidedLineFields {
        first_elided_line,
        last_elided_line,
    } = lines.into();
    format!(
        "\n[... {} bytes elided (lines {first_elided_line}-{last_elided_line}, about {} tokens). \
         The full output ({} bytes, {} lines) is saved as {handle}; read that handle \
         to see the elided part.]\n",
        elided.bytes, elided.tokens, original.bytes, original.lines,
    )
}

/// The byte range a window asks for, clamped to the text and snapped to
/// character boundaries.
fn window_bounds(text: &str, window: ReadWindow) -> (usize, usize) {
    match window {
        ReadWindow::Lines { start, count } => {
            let begin = line_start(text, start);
            let end = line_start(text, start.saturating_add(count));
            (begin, end.max(begin))
        }
        ReadWindow::Bytes { offset, len } => {
            let begin = text.floor_char_boundary(to_usize(offset).min(text.len()));
            let end = text.ceil_char_boundary(to_usize(offset.saturating_add(len)).min(text.len()));
            (begin, end.max(begin))
        }
    }
}

/// The byte offset where line `line` starts, or the end of the text if it
/// has fewer lines.
fn line_start(text: &str, line: LineNumber) -> usize {
    // Line 1 starts the text, and line n follows newline n - 1.
    let Some(skip) = line.get().checked_sub(2) else {
        return 0;
    };
    let skip = to_usize(skip);
    text.match_indices('\n')
        .nth(skip)
        .map_or(text.len(), |(index, _)| index + 1)
}

/// `percent` percent of `value`, rounded down, without overflow.
fn percent_of(value: u64, percent: u8) -> u64 {
    let scaled = u128::from(value) * u128::from(percent) / 100;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

fn newlines(text: &str) -> u64 {
    text.bytes().map(|b| u64::from(b == b'\n')).sum()
}

fn line_count(text: &str) -> u64 {
    newlines(text) + u64::from(!text.is_empty() && !text.ends_with('\n'))
}

fn to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    mod evidence;

    use std::fmt::Write as _;

    use serde_json::json;
    use verona_store::objects::MemoryObjectStore;
    use verona_tokens::{
        estimator::{Precision, TokenEstimate, TokenizerFamily},
        heuristic::HeuristicEstimator,
    };
    use verona_types::{Blake3Digest, SpillHandle};

    use super::*;

    fn test_limits(bytes: u64, tokens: u64) -> SpillLimits {
        SpillLimits::new(ByteSize::new(bytes), BaselineTokens::new(tokens))
    }

    fn line(number: u64) -> LineNumber {
        LineNumber::new(number).expect("a test line number is at least 1")
    }

    fn spiller(policy: SpillPolicy) -> (Spiller, Arc<MemoryObjectStore>) {
        let store = Arc::new(MemoryObjectStore::new());
        let spiller = Spiller::new(
            Arc::<MemoryObjectStore>::clone(&store),
            Arc::new(HeuristicEstimator::new()),
            policy,
        );
        (spiller, store)
    }

    fn numbered(lines: usize) -> String {
        let mut text = String::new();
        for n in 1..=lines {
            writeln!(text, "line {n:04}").expect("writes to a string");
        }
        text
    }

    fn spill(spiller: &Spiller, tool: &str, text: &str) -> Spilled {
        spiller
            .spill_text(tool, text)
            .expect("spills")
            .expect("over the limit")
    }

    /// The two line numbers that the record writes.
    fn first_and_last(record: &TruncationRecord) -> (u64, u64) {
        let fields = ElidedLineFields::from(record.elided_lines);
        (fields.first_elided_line.get(), fields.last_elided_line)
    }

    /// Checks every invariant a truncation must keep.
    fn assert_consistent(spiller: &Spiller, text: &str, out: &Spilled) {
        let record = &out.record;
        let estimator = HeuristicEstimator::new();
        let head = to_usize(record.head_bytes);
        let tail = to_usize(record.tail_bytes);

        assert_eq!(spiller.resolve(&record.handle).expect("resolves"), text);
        assert_eq!(record.original, TextSize::measure(text, &estimator));
        assert_eq!(record.output, TextSize::measure(&out.text, &estimator));
        assert!(
            record.output.bytes <= record.limits.max_bytes.get(),
            "{record:?}"
        );
        assert!(
            record.output.tokens <= record.limits.max_tokens,
            "{record:?}"
        );

        assert!(head + tail < text.len());
        assert!(out.text.starts_with(&text[..head]));
        assert!(out.text.ends_with(&text[text.len() - tail..]));
        assert!(out.text.contains(&record.handle.to_string()));

        let middle = &text[head..text.len() - tail];
        assert_eq!(record.elided, TextSize::measure(middle, &estimator));
        assert_eq!(
            record.kept.bytes + record.elided.bytes,
            record.original.bytes
        );
        assert_eq!(record.kept.bytes, record.head_bytes + record.tail_bytes);
        assert_eq!(
            record.kept.tokens,
            estimator
                .count_text(&format!("{}{}", &text[..head], &text[text.len() - tail..]))
                .tokens
        );
        let (first, last) = first_and_last(record);
        assert_eq!(last + 1 - first, record.elided.lines);
    }

    #[test]
    fn small_results_pass_through_unchanged() {
        let (spiller, store) = spiller(SpillPolicy::default());
        assert!(
            spiller
                .spill_text("shell", "ok\n")
                .expect("spills")
                .is_none()
        );
        assert!(spiller.spill_text("shell", "").expect("spills").is_none());

        let result = ToolResult::new(vec![
            ToolContent::text("one"),
            ToolContent::image(MediaType::IMAGE_PNG, "AA=="),
        ])
        .with_structured(json!({"n": 1}));
        let out = spiller
            .spill_result("shell", result.clone())
            .expect("spills");
        assert_eq!(out.result, result);
        assert_eq!(out.record, None);
        assert!(store.is_empty(), "nothing is stored for small output");
    }

    #[test]
    fn stored_truncation_and_visible_marker_keep_their_bytes() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(210, 100)));
        let out = spill(&spiller, "shell", &numbered(40));
        // Captured before the limit types changed in #939.
        let stored = r#"{"tool":"shell","handle":"spill:87da16d7bbd433af18220941a9583b1b07f577e38c8908fb7bc321bf5de5f313","limits":{"max_bytes":210,"max_tokens":100,"head_percent":50},"original":{"bytes":400,"tokens":134,"lines":40},"kept":{"bytes":0,"tokens":0,"lines":0},"elided":{"bytes":400,"tokens":134,"lines":40},"output":{"bytes":218,"tokens":73,"lines":1},"head_bytes":0,"tail_bytes":0,"first_elided_line":1,"last_elided_line":40}"#;
        let record: TruncationRecord = serde_json::from_str(stored).unwrap();
        assert_eq!(serde_json::to_string(&record).unwrap(), stored);
        assert_eq!(out.record, record);
        assert_eq!(
            out.text,
            "[... 400 bytes elided (lines 1-40, about 134 tokens). The full output (400 bytes, 40 lines) is saved as spill:87da16d7bbd433af18220941a9583b1b07f577e38c8908fb7bc321bf5de5f313; read that handle to see the elided part.]\n"
        );
    }

    /// Counts a text of up to 400 bytes as free and a longer one as over any
    /// limit, so a head and a tail can hold a whole text that is over.
    #[derive(Debug)]
    struct FreeInParts(TokenizerFamily);

    impl TokenEstimator for FreeInParts {
        fn family(&self) -> &TokenizerFamily {
            &self.0
        }

        fn count_text(&self, text: &str) -> TokenEstimate {
            let tokens = if text.len() <= 400 { 0 } else { 1_000 };
            TokenEstimate::new(tokens, Precision::Heuristic)
        }
    }

    #[test]
    fn a_truncation_that_leaves_out_no_line_keeps_its_bytes() {
        let spiller = Spiller::new(
            Arc::new(MemoryObjectStore::new()),
            Arc::new(FreeInParts(TokenizerFamily::new("free-in-parts"))),
            SpillPolicy::new(test_limits(u64::MAX, 500)),
        );
        let text = numbered(60);
        let out = spill(&spiller, "shell", &text);
        // Captured before the elided lines had a type (#940).
        let stored = r#"{"tool":"shell","handle":"spill:88dfd9f6f03491bdb2cd67eab52a24a147d655b820b05b8f8f59af583cf64d2e","limits":{"max_bytes":18446744073709551615,"max_tokens":500,"head_percent":50},"original":{"bytes":600,"tokens":1000,"lines":60},"kept":{"bytes":600,"tokens":1000,"lines":60},"elided":{"bytes":0,"tokens":0,"lines":0},"output":{"bytes":815,"tokens":1000,"lines":61},"head_bytes":400,"tail_bytes":200,"first_elided_line":41,"last_elided_line":40}"#;
        assert_eq!(serde_json::to_string(&out.record).unwrap(), stored);
        assert_eq!(
            serde_json::from_str::<TruncationRecord>(stored).unwrap(),
            out.record
        );
        assert_eq!(
            out.record.elided_lines,
            ElidedLines::Empty {
                at: LineNumber::new(41).unwrap()
            }
        );
        let (head, tail) = text.split_at(400);
        assert_eq!(
            out.text,
            format!(
                "{head}[... 0 bytes elided (lines 41-40, about 0 tokens). The full output (600 bytes, 60 lines) is saved as spill:88dfd9f6f03491bdb2cd67eab52a24a147d655b820b05b8f8f59af583cf64d2e; read that handle to see the elided part.]\n{tail}"
            )
        );
    }

    #[test]
    fn elided_lines_read_and_write_two_numbers() {
        for (first, last) in [(1, 0), (1, 1), (5, 4), (5, 5), (5, 9)] {
            let json = format!(r#"{{"first_elided_line":{first},"last_elided_line":{last}}}"#);
            let lines: ElidedLines = serde_json::from_str(&json).unwrap();
            assert_eq!(matches!(lines, ElidedLines::Empty { .. }), last < first);
            assert_eq!(serde_json::to_string(&lines).unwrap(), json);
        }
        for (first, last, message) in [
            (0, 3, ZeroLineNumber.to_string()),
            (
                5,
                3,
                "elided lines cannot start at line 5 and end at line 3".to_owned(),
            ),
        ] {
            let error = serde_json::from_value::<ElidedLines>(
                json!({"first_elided_line": first, "last_elided_line": last}),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn token_limited_spill_keeps_the_same_complete_lines_around_the_marker() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(1_000, 87)));
        let line = "éa🙂日e\u{301}\n";
        let text = line.repeat(40);
        let out = spill(&spiller, "shell", &text);
        assert_consistent(&spiller, &text, &out);
        // Captured with the two separate searches before #1045.
        assert_eq!((out.record.head_bytes, out.record.tail_bytes), (14, 14));
        assert_eq!(
            out.text,
            format!(
                "{line}[... 532 bytes elided (lines 2-39, about 178 tokens). The full output (560 bytes, 40 lines) is saved as spill:23e2f7f2d697be47f2dee83ffe1380416f45e5c1c1913d4ff46fc98842c1b3c9; read that handle to see the elided part.]\n{line}"
            )
        );
    }

    #[test]
    fn output_exactly_at_the_limits_passes_through() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(30, 10)));
        let text = "x".repeat(30);
        assert!(spiller.spill_text("t", &text).expect("spills").is_none());
        let text = "x".repeat(31);
        assert!(spiller.spill_text("t", &text).expect("spills").is_some());
    }

    #[test]
    fn large_output_keeps_head_and_tail_and_resolves_to_the_full_text() {
        let (spiller, store) = spiller(SpillPolicy::new(test_limits(1_000, 100_000)));
        let text = numbered(500);
        let out = spill(&spiller, "shell", &text);
        assert_consistent(&spiller, &text, &out);
        assert_eq!(store.len(), 1);

        let record = &out.record;
        assert_eq!(record.tool, "shell");
        assert_eq!(record.original.bytes, 5_000);
        assert_eq!(record.original.lines, 500);
        assert_eq!(record.original.tokens, BaselineTokens::new(1_667));
        // Cut on line breaks: the head and tail hold whole lines.
        assert_eq!(record.head_bytes % 10, 0);
        assert_eq!(record.tail_bytes % 10, 0);
        let (first, last) = first_and_last(record);
        assert_eq!(first, record.head_bytes / 10 + 1);
        assert_eq!(last, 500 - record.tail_bytes / 10);
        assert_eq!(record.kept.lines + record.elided.lines, 500);
        assert!(out.text.starts_with("line 0001\n"));
        assert!(out.text.ends_with("line 0500\n"));
        assert!(out.text.contains(&format!(
            "\n[... {} bytes elided (lines {first}-{last},",
            record.elided.bytes
        )));
    }

    #[test]
    fn the_token_limit_alone_triggers_truncation() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(u64::MAX, 200)));
        let text = numbered(200);
        let out = spill(&spiller, "shell", &text);
        assert_consistent(&spiller, &text, &out);
        assert!(out.record.output.tokens <= BaselineTokens::new(200));
        assert!(out.record.output.bytes < 2_000);
    }

    #[test]
    fn per_tool_overrides_apply() {
        let policy = SpillPolicy::new(test_limits(500, 10_000))
            .with_override("read_file", SpillLimits::UNLIMITED)
            .with_override("grep", test_limits(800, 10_000).with_head_percent(100));
        let (spiller, _) = spiller(policy);
        let text = numbered(100);

        assert!(
            spiller
                .spill_text("read_file", &text)
                .expect("spills")
                .is_none()
        );

        let shell = spill(&spiller, "shell", &text);
        assert_consistent(&spiller, &text, &shell);
        assert_eq!(shell.record.limits.max_bytes, ByteSize::new(500));

        let grep = spill(&spiller, "grep", &text);
        assert_consistent(&spiller, &text, &grep);
        assert_eq!(grep.record.limits.max_bytes, ByteSize::new(800));
        assert_eq!(grep.record.tail_bytes, 0);
        assert!(grep.record.head_bytes > shell.record.head_bytes);
        assert!(
            grep.text
                .ends_with("read that handle to see the elided part.]\n")
        );
    }

    #[test]
    fn head_percent_zero_keeps_only_the_tail() {
        let limits = test_limits(600, 10_000).with_head_percent(0);
        let (spiller, _) = spiller(SpillPolicy::new(limits));
        let text = numbered(100);
        let out = spill(&spiller, "shell", &text);
        assert_consistent(&spiller, &text, &out);
        assert_eq!(out.record.head_bytes, 0);
        assert_eq!(first_and_last(&out.record).0, 1);
        assert!(out.text.starts_with("[... "));
        assert!(out.text.ends_with("line 0100\n"));
    }

    #[test]
    fn limits_too_small_for_the_marker_keep_only_the_marker() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(10, 10)));
        let text = numbered(50);
        let out = spill(&spiller, "shell", &text);
        assert_eq!(out.record.head_bytes, 0);
        assert_eq!(out.record.tail_bytes, 0);
        assert_eq!(out.record.elided.bytes, 500);
        assert_eq!(out.record.kept, TextSize::default());
        assert_eq!(spiller.resolve(&out.record.handle).expect("resolves"), text);
    }

    #[test]
    fn truncation_is_consistent_across_limits_and_multibyte_text() {
        let samples = [
            numbered(1_000),
            "é".repeat(3_000),
            "日本語のテキスト🙂 ".repeat(400),
            format!("{}\n{}", "a".repeat(5_000), "b".repeat(5_000)),
            "x\n".repeat(5_000),
        ];
        for text in &samples {
            for max_bytes in [400, 777, 1_024, 4_096] {
                for max_tokens in [150, 333, 10_000] {
                    for head_percent in [0, 30, 50, 100] {
                        let limits =
                            test_limits(max_bytes, max_tokens).with_head_percent(head_percent);
                        let (spiller, _) = spiller(SpillPolicy::new(limits));
                        let out = spill(&spiller, "t", text);
                        assert_consistent(&spiller, text, &out);
                    }
                }
            }
        }
    }

    #[test]
    fn spilling_the_same_output_twice_stores_one_object() {
        let (spiller, store) = spiller(SpillPolicy::new(test_limits(300, 10_000)));
        let text = numbered(100);
        let first = spill(&spiller, "a", &text);
        let second = spill(&spiller, "b", &text);
        assert_eq!(first.record.handle, second.record.handle);
        assert_eq!(first.text, second.text);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn results_keep_non_text_blocks_and_metadata() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(400, 10_000)));
        let first = numbered(60);
        let second = numbered(5);
        let result = ToolResult::new(vec![
            ToolContent::image(MediaType::IMAGE_PNG, "AA=="),
            ToolContent::text(first.clone()),
            ToolContent::image(MediaType::IMAGE_JPEG, "BB=="),
            ToolContent::text(second.clone()),
        ])
        .with_structured(json!({"exit": 0}))
        .with_error(true);

        let out = spiller.spill_result("shell", result).expect("spills");
        let record = out.record.expect("truncated");
        let full = format!("{first}\n{second}");
        assert_eq!(spiller.resolve(&record.handle).expect("resolves"), full);
        assert_eq!(record.original.bytes, ByteSize::from_len(full.len()).get());

        let content = &out.result.content;
        assert_eq!(content.len(), 3);
        assert_eq!(content[0], ToolContent::image(MediaType::IMAGE_PNG, "AA=="));
        assert_eq!(
            content[2],
            ToolContent::image(MediaType::IMAGE_JPEG, "BB==")
        );
        let text = content[1].as_text().expect("text block");
        assert_eq!(ByteSize::from_len(text.len()).get(), record.output.bytes);
        assert!(text.starts_with("line 0001\n"));
        assert!(text.ends_with("line 0005\n"));
        assert_eq!(out.result.structured, Some(json!({"exit": 0})));
        assert!(out.result.is_error);
    }

    #[test]
    fn pages_read_lines_and_bytes() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(300, 10_000)));
        let text = numbered(100);
        let handle = spill(&spiller, "shell", &text).record.handle;

        let page = spiller
            .read(
                &handle,
                ReadWindow::Lines {
                    start: line(41),
                    count: 3,
                },
            )
            .expect("reads");
        assert_eq!(page.text, "line 0041\nline 0042\nline 0043\n");
        assert_eq!(
            (page.first_line, page.last_line),
            (Some(line(41)), Some(line(43)))
        );
        assert_eq!(page.offset, 400);
        assert_eq!(page.total.lines, 100);
        assert!(!page.cut_short);

        let page = spiller
            .read(
                &handle,
                ReadWindow::Bytes {
                    offset: 995,
                    len: 10,
                },
            )
            .expect("reads");
        assert_eq!(page.text, "0100\n");
        assert_eq!(
            (page.first_line, page.last_line),
            (Some(line(100)), Some(line(100)))
        );
        assert!(!page.cut_short);

        let page = spiller
            .read(
                &handle,
                ReadWindow::Lines {
                    start: LineNumber::FIRST,
                    count: 1_000,
                },
            )
            .expect("reads");
        assert_eq!(page.text, text[..300]);
        assert_eq!(
            (page.first_line, page.last_line),
            (Some(LineNumber::FIRST), Some(line(30)))
        );
        assert!(page.cut_short);

        let page = spiller
            .read(
                &handle,
                ReadWindow::Lines {
                    start: line(101),
                    count: 5,
                },
            )
            .expect("reads");
        assert_eq!(page.text, "");
        assert_eq!((page.first_line, page.last_line), (None, None));
        assert_eq!(page.offset, 1_000);
        assert!(!page.cut_short);
    }

    #[test]
    fn windows_and_pages_keep_their_json_and_zero_still_reads() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(300, 10_000)));
        let text = numbered(100);
        let handle = spill(&spiller, "shell", &text).record.handle;

        // A window's start of 0 reads from line 1, as it always has.
        let from_zero: ReadWindow =
            serde_json::from_value(json!({"by": "lines", "start": 0, "count": 2})).expect("window");
        let from_one: ReadWindow =
            serde_json::from_value(json!({"by": "lines", "start": 1, "count": 2})).expect("window");
        assert_eq!(from_zero, from_one);
        assert_eq!(
            from_one,
            ReadWindow::Lines {
                start: LineNumber::FIRST,
                count: 2
            }
        );
        let window = ReadWindow::Lines {
            start: line(41),
            count: 3,
        };
        assert_eq!(
            serde_json::to_value(window).expect("serializes"),
            json!({"by": "lines", "start": 41, "count": 3})
        );

        // An empty page still writes and reads 0 for its lines.
        let empty = spiller
            .read(
                &handle,
                ReadWindow::Lines {
                    start: line(101),
                    count: 5,
                },
            )
            .expect("reads");
        let json = serde_json::to_value(&empty).expect("serializes");
        assert_eq!(
            (&json["first_line"], &json["last_line"]),
            (&json!(0), &json!(0))
        );
        assert_eq!(
            serde_json::from_value::<SpillPage>(json).expect("reads back"),
            empty
        );

        let page = spiller.read(&handle, window).expect("reads");
        let json = serde_json::to_value(&page).expect("serializes");
        assert_eq!(
            (&json["first_line"], &json["last_line"]),
            (&json!(41), &json!(43))
        );
        assert_eq!(
            serde_json::from_value::<SpillPage>(json).expect("reads back"),
            page
        );
    }

    #[test]
    fn byte_pages_report_the_snapped_start_and_clamp_at_eof() {
        let (spiller, store) = spiller(SpillPolicy::default());
        for text in ["", "éAB", "€🦀"] {
            let stored = store.put(&MediaType::TEXT_UTF8, text.as_bytes()).unwrap();
            let handle = SpillHandle::from_digest(stored.meta.digest);
            let page = |offset| {
                spiller
                    .read(&handle, ReadWindow::Bytes { offset, len: 1 })
                    .unwrap()
            };
            for (start, ch) in text.char_indices() {
                for byte in start..start + ch.len_utf8() {
                    let part = page(byte as u64);
                    assert_eq!(part.offset, start as u64);
                    assert_eq!(part.text, ch.to_string());
                }
            }
            let end = text.len() as u64;
            for offset in [end, end + 1, u64::MAX] {
                let part = page(offset);
                assert_eq!(part.offset, end);
                assert_eq!(part.text, "");
                assert_eq!((part.first_line, part.last_line), (None, None));
            }
        }
    }

    #[test]
    fn a_zero_token_page_still_advances_one_character() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(100, 0)));
        let handle = spill(&spiller, "shell", "🙂a").record.handle;
        let page = spiller
            .read(&handle, ReadWindow::Bytes { offset: 0, len: 5 })
            .expect("reads");
        assert_eq!(page.text, "🙂");
        assert!(page.cut_short);
    }

    #[test]
    fn pages_follow_the_token_limit_and_character_boundaries() {
        let (spiller, _) = spiller(SpillPolicy::new(test_limits(1_000, 5)));
        let text = "é".repeat(500);
        let handle = spill(&spiller, "shell", &text).record.handle;

        let page = spiller
            .read(
                &handle,
                ReadWindow::Bytes {
                    offset: 3,
                    len: 100,
                },
            )
            .expect("reads");
        assert_eq!(page.offset, 2, "an offset inside a character moves back");
        assert_eq!(page.text, "é".repeat(7));
        assert!(page.cut_short);
    }

    #[test]
    fn unknown_or_binary_handles_fail() {
        let (spiller, store) = spiller(SpillPolicy::default());
        let missing = SpillHandle::from_digest(Blake3Digest::of(b"missing"));
        assert!(matches!(
            spiller.resolve(&missing),
            Err(SpillError::Store(ObjectError::NotFound(_)))
        ));

        let digest = store
            .put(&MediaType::OCTET_STREAM, &[0xff, 0xfe])
            .expect("stores")
            .meta
            .digest;
        let binary = SpillHandle::from_digest(digest);
        assert!(matches!(spiller.resolve(&binary), Err(SpillError::NotText(h)) if h == binary));
    }

    #[test]
    fn records_and_policies_serialize() {
        let policy = SpillPolicy::default().with_override("grep", test_limits(1, 2));
        let json = serde_json::to_value(&policy).expect("serializes");
        assert_eq!(
            json,
            json!({
                "default": {"max_bytes": 32_768, "max_tokens": 8_000, "head_percent": 50},
                "overrides": {"grep": {"max_bytes": 1, "max_tokens": 2, "head_percent": 50}},
            })
        );
        let back: SpillPolicy = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, policy);

        let (spiller, _) = spiller(SpillPolicy::new(test_limits(300, 10_000)));
        let record = spill(&spiller, "shell", &numbered(100)).record;
        let json = serde_json::to_value(&record).expect("serializes");
        let back: TruncationRecord = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, record);
    }
}
