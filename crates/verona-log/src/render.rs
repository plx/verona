//! Apply a checked request before inspecting a value (#1056, #1057).
//!
//! Descendants write directly into the root's buffer. Only whole atoms (an
//! escaped character, scalar or replacement) may cross a truncation boundary.
//! Message assembly (#1059) preserves each projected slot as a whole.
//! Collection traversal (#1058) shares these limits with other descendants.

use std::borrow::Cow;
use std::fmt;

use verona_types::secret::REDACTED;

use crate::{
    Context, Loggable, RenderResult,
    policy::{self, Decision, Inherit, Permits, Strategy},
    scalar::Scalar,
};

const MAX_DEPTH: usize = 6;
const MAX_CHILDREN: usize = 16;
const MAX_VISITS: usize = 1024;
pub(crate) const TEXT_BYTES: usize = 1024;
const MESSAGE_BYTES: usize = 8 * 1024;
const ELLIPSIS: &str = "…";

/// Render an approved representation without dispatching or installing a subscriber.
///
/// `render` does not consult environment variables or initialize process state.
///
/// ```
/// use verona_log::{Context, render};
/// let context = Context::strict();
/// assert_eq!(render(&context, &42_u64), "42");
/// assert_eq!(render(&context, "private"), "[REDACTED]");
/// ```
#[must_use]
pub fn render<T: Loggable + ?Sized>(context: &Context, value: &T) -> String {
    text::<T, Inherit>(context, value)
}

/// Present a checked value as text without retaining the caller's borrow.
#[must_use]
pub fn text<T: Loggable + ?Sized, R>(context: &Context, value: &T) -> String
where
    T::Policy: Permits<T, R>,
{
    project::<T, R>(context, value).into_text()
}

// No source, deferred formatter or reference back to the writer. The
// replacement variant remains distinct even when a user writes the marker.
pub(crate) enum Projected {
    Text(String),
    Scalar(Scalar),
    Replacement(Cow<'static, str>),
}

impl Projected {
    pub(crate) fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Scalar(scalar) => scalar.to_string(),
            Self::Replacement(text) => text.into_owned(),
        }
    }
}

fn hidden<T: Loggable + ?Sized, R>(context: &Context, value: &T) -> Option<Cow<'static, str>>
where
    T::Policy: Permits<T, R>,
{
    match <T::Policy as Permits<T, R>>::CLASS.decision(context.reveals_private()) {
        Decision::Visible => None,
        Decision::Hidden(Strategy::Correlate) => {
            Some(policy::tag::<T, R>(context, value).map_or(Cow::Borrowed(REDACTED), Cow::Owned))
        }
        Decision::Hidden(Strategy::Mask | Strategy::Fixed) => {
            let sentinel = policy::replacement::<T, R>();
            Some(Cow::Borrowed(
                if sentinel.is_empty() || sentinel.len() > TEXT_BYTES || sentinel.contains(control)
                {
                    REDACTED
                } else {
                    sentinel
                },
            ))
        }
    }
}

pub(crate) fn project<T: Loggable + ?Sized, R>(context: &Context, value: &T) -> Projected
where
    T::Policy: Permits<T, R>,
{
    if let Some(sentinel) = hidden::<T, R>(context, value) {
        return Projected::Replacement(sentinel);
    }
    let mut output = Output {
        visits: 1,
        ..Output::default()
    };
    if Visible::write(context, &mut output, 1, value).is_err() {
        return Projected::Replacement(Cow::Borrowed(REDACTED));
    }
    match output.scalar {
        Some(scalar) => Projected::Scalar(scalar),
        None => Projected::Text(output.text),
    }
}

// An error invalidates the entire projection, including any writes made
// by a caller that ignored a child's error.
#[derive(Default)]
struct Output {
    text: String,
    scalar: Option<Scalar>,
    safe_end: usize,
    visits: usize,
    exhausted: bool,
    failed: bool,
}

impl Output {
    fn append(&mut self, atom: &str) {
        if atom.len() > MESSAGE_BYTES - self.text.len() {
            self.truncate(self.safe_end);
            self.exhausted = true;
        } else {
            self.text.push_str(atom);
            if self.text.len() <= MESSAGE_BYTES - ELLIPSIS.len() {
                self.safe_end = self.text.len();
            }
        }
    }

    fn truncate(&mut self, end: usize) {
        self.safe_end = self.safe_end.min(end);
        self.text.truncate(self.safe_end);
        self.text.push_str(ELLIPSIS);
        if self.text.len() <= MESSAGE_BYTES - ELLIPSIS.len() {
            self.safe_end = self.text.len();
        }
    }

    fn flush_scalar(&mut self) {
        if let Some(scalar) = self.scalar.take() {
            self.append(&scalar.to_string());
        }
    }
}

/// Assemble approved slots and literals under one output budget.
#[derive(Default)]
pub struct Message(Output);

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message").finish_non_exhaustive()
    }
}

impl Message {
    /// Avoid formatting numeric slots after truncation.
    #[must_use]
    pub fn active(&self) -> bool {
        !self.0.exhausted
    }

    /// Copy one escaped character at a time from the decoded template.
    pub fn literal(&mut self, text: &'static str) {
        for ch in text.chars() {
            if self.0.exhausted {
                break;
            }
            if control(ch) {
                self.0.append(&ch.escape_debug().to_string());
            } else {
                self.0.append(ch.encode_utf8(&mut [0; 4]));
            }
        }
    }

    /// Keep a slot whole. Splitting it might cut a replacement in half.
    pub fn push(&mut self, slot: &str) {
        if !self.0.exhausted {
            self.0.append(slot);
        }
    }

    /// Return the completed message.
    #[must_use]
    pub fn finish(self) -> String {
        self.0.text
    }
}

/// A write-only destination for one approved value.
///
/// Write reviewed fragments with [`text`](Self::text) and recurse through
/// [`child`](Self::child). A child's policy is always independent of its
/// parent's. Propagate errors with `?`. No partial result is observable.
pub struct Visible<'a> {
    context: &'a Context,
    output: &'a mut Output,
    depth: usize,
    children: usize,
    text_bytes: usize,
    text_end: usize,
    truncated: bool,
}

impl fmt::Debug for Visible<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Visible").finish_non_exhaustive()
    }
}

impl<'a> Visible<'a> {
    fn write<T: Loggable + ?Sized>(
        context: &'a Context,
        output: &'a mut Output,
        depth: usize,
        value: &T,
    ) -> RenderResult {
        let text_end = output.text.len();
        let mut writer = Self {
            context,
            output,
            depth,
            children: 0,
            text_bytes: 0,
            text_end,
            truncated: false,
        };
        if value.write_visible(&mut writer).is_err() || writer.output.failed {
            writer.output.failed = true;
            return Err(fmt::Error);
        }
        Ok(())
    }

    fn active(&self) -> Result<bool, fmt::Error> {
        if self.output.failed {
            return Err(fmt::Error);
        }
        Ok(!self.output.exhausted && !self.truncated)
    }

    /// Write approved text, escaping controls. The 1 KiB limit includes
    /// escapes and is shared across all fragments of this value.
    ///
    /// # Errors
    /// Returns an error if the current projection failed.
    pub fn text(&mut self, text: &str) -> RenderResult {
        self.escaped(text, None)
    }

    pub(crate) fn string(&mut self, text: &str) -> RenderResult {
        self.escaped(text, (self.depth > 1).then_some('"'))
    }

    pub(crate) fn character(&mut self, ch: char) -> RenderResult {
        self.escaped(
            ch.encode_utf8(&mut [0; 4]),
            (self.depth > 1).then_some('\''),
        )
    }

    fn escaped(&mut self, text: &str, quote: Option<char>) -> RenderResult {
        if !self.active()? {
            return Ok(());
        }
        self.output.flush_scalar();
        let start = self.output.text.len();
        let prior_cut = self.text_end;
        if let Some(ch) = quote {
            // Reserve the closing quote. A locally truncated child can
            // still have visible siblings in the enclosing structure.
            if self.text_bytes + 2 > TEXT_BYTES {
                self.truncate_text();
                return Ok(());
            }
            self.text_bytes += 1;
            self.fragment(ch.encode_utf8(&mut [0; 4]));
        }
        for ch in text.chars() {
            if self.truncated || self.output.exhausted {
                break;
            }
            if control(ch) || quote.is_some_and(|q| ch == q || ch == '\\') {
                self.fragment(&ch.escape_debug().to_string());
            } else {
                self.fragment(ch.encode_utf8(&mut [0; 4]));
            }
        }
        if let Some(ch) = quote
            && !self.output.exhausted
            && (!self.truncated || self.text_end > start)
        {
            self.output.append(ch.encode_utf8(&mut [0; 4]));
            // A later fragment must keep both quotes or omit the whole string.
            self.text_end = if self.text_bytes <= TEXT_BYTES - ELLIPSIS.len() {
                self.output.text.len()
            } else {
                prior_cut
            };
        }
        Ok(())
    }

    fn truncate_text(&mut self) {
        self.output.truncate(self.text_end);
        self.truncated = true;
    }

    fn fragment(&mut self, atom: &str) {
        if atom.len() > TEXT_BYTES - self.text_bytes {
            self.truncate_text();
        } else {
            self.output.append(atom);
            self.text_bytes += atom.len();
            if self.text_bytes <= TEXT_BYTES - ELLIPSIS.len() {
                self.text_end = self.output.text.len();
            }
        }
    }

    pub(crate) fn scalar(&mut self, scalar: Scalar) -> RenderResult {
        if self.active()? {
            self.output.flush_scalar();
            if self.depth == 1 && self.output.text.is_empty() {
                self.output.scalar = Some(scalar);
            } else {
                self.output.append(&scalar.to_string());
            }
        }
        Ok(())
    }

    // Depth exhaustion is local. Leave the closing delimiter in place
    // because the enclosing value may still write more siblings.
    pub(crate) fn delimited(
        &mut self,
        open: &str,
        close: &str,
        body: impl FnOnce(&mut Self) -> RenderResult,
    ) -> RenderResult {
        self.text(open)?;
        if self.depth == MAX_DEPTH {
            self.text(ELLIPSIS)?;
        } else if self.active()? {
            body(self)?;
        }
        self.text(close)
    }

    // Only standard collections supply iterators. Bound iteration itself
    // even when subsequent child writes would be ignored.
    pub(crate) fn entries<T: Loggable>(
        &mut self,
        mut items: impl ExactSizeIterator<Item = T>,
    ) -> RenderResult {
        if items.len() == 0 {
            return self.text("[]");
        }
        self.delimited("[", "]", |out| {
            let count = items.len();
            for index in 0..count.min(MAX_CHILDREN) {
                if index != 0 {
                    out.text(", ")?;
                }
                // Even one next() can scan many empty hash buckets.
                if !out.reserve_child()? {
                    return Ok(());
                }
                let item = items.next().ok_or(fmt::Error)?;
                out.write_child::<T, Inherit>(&item)?;
            }
            if count > MAX_CHILDREN {
                out.text(", ")?;
                out.text(ELLIPSIS)?;
            }
            Ok(())
        })
    }

    /// Write a child under its own declared policy. Stop before invoking
    /// another hook once the depth, visit, collection or output limit is reached.
    ///
    /// # Errors
    /// A failed child invalidates the enclosing value.
    pub fn child<T: Loggable + ?Sized>(&mut self, value: &T) -> RenderResult {
        self.child_as::<T, Inherit>(value)
    }

    pub(crate) fn child_as<T: Loggable + ?Sized, R>(&mut self, value: &T) -> RenderResult
    where
        T::Policy: Permits<T, R>,
    {
        if self.reserve_child()? {
            self.write_child::<T, R>(value)?;
        }
        Ok(())
    }

    fn reserve_child(&mut self) -> Result<bool, fmt::Error> {
        if !self.active()? {
            return Ok(false);
        }
        self.output.flush_scalar();
        if self.output.text.len() == MESSAGE_BYTES || self.output.visits == MAX_VISITS {
            self.output.truncate(self.output.safe_end);
            self.output.exhausted = true;
        } else if self.depth == MAX_DEPTH || self.children == MAX_CHILDREN {
            self.output.truncate(self.output.safe_end);
            self.truncated = true;
        } else {
            self.children += 1;
            self.output.visits += 1;
            return Ok(true);
        }
        Ok(false)
    }

    fn write_child<T: Loggable + ?Sized, R>(&mut self, value: &T) -> RenderResult
    where
        T::Policy: Permits<T, R>,
    {
        if let Some(sentinel) = hidden::<T, R>(self.context, value) {
            self.output.append(&sentinel);
        } else {
            Visible::write(self.context, self.output, self.depth + 1, value)?;
        }
        Ok(())
    }
}

/// A single reserved visit, consumed by the declared child projection.
/// Reserving before an extraction keeps views within the traversal budget.
pub struct Child<'a, 'out>(&'a mut Visible<'out>);

impl fmt::Debug for Child<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Child").finish_non_exhaustive()
    }
}

impl<'a, 'out> Child<'a, 'out> {
    /// Start a field only while there is room to visit it.
    ///
    /// # Errors
    /// Propagate a failed writer without exposing partial output.
    pub fn start(
        out: &'a mut Visible<'out>,
        prefix: &'static str,
    ) -> Result<Option<Self>, fmt::Error> {
        if !out.reserve_child()? {
            return Ok(None);
        }
        out.text(prefix)?;
        if out.output.text.len() == MESSAGE_BYTES {
            out.output.truncate(out.output.safe_end);
            out.output.exhausted = true;
        }
        Ok(out.active()?.then_some(Self(out)))
    }

    /// Use the field's own checked request for this visit.
    ///
    /// # Errors
    /// A failed child invalidates the enclosing value.
    pub fn write<T: Loggable + ?Sized, R>(self, value: &T) -> RenderResult
    where
        T::Policy: Permits<T, R>,
    {
        self.0.write_child::<T, R>(value)
    }
}

// Keep line separators and direction overrides out of human log lines too.
fn control(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::{Inherit, MAX_VISITS, MESSAGE_BYTES, Output, Projected, project};
    use crate::{
        Context, Loggable, RenderResult, Visible,
        policy::{Keep, Public, Request, Rules, SensitiveMask, WithReason},
        render,
    };

    #[test]
    fn a_collection_checks_each_remaining_budget_before_advancing() {
        struct Probe(Cell<usize>);
        impl Loggable for Probe {
            type Policy = Rules<Public>;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                out.entries(
                    [false; 3]
                        .into_iter()
                        .inspect(|_| self.0.set(self.0.get() + 1)),
                )
            }
        }

        for (bytes_left, visits_left, expected) in [
            (20, 3, 3),
            (20, 1, 1),
            (20, 0, 0),
            (1, 3, 0),
            (3, 3, 1),
            (6, 3, 1),
            (8, 3, 1),
            (9, 3, 2),
        ] {
            let mut output = Output {
                text: "x".repeat(MESSAGE_BYTES - bytes_left),
                visits: MAX_VISITS - visits_left,
                ..Output::default()
            };
            let probe = Probe(Cell::new(0));
            Visible::write(&Context::strict(), &mut output, 1, &probe).unwrap();
            assert_eq!(
                probe.0.get(),
                expected,
                "{bytes_left} bytes and {visits_left} visits left"
            );
        }
    }

    struct Pair<'a>(&'a str);

    impl Loggable for Pair<'_> {
        type Policy = Rules<Public>;

        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            // This test type uses only synthetic labels.
            out.child_as::<_, Request<Public, Keep, WithReason>>(self.0)?;
            out.text(", next: ")?;
            out.child(&false)
        }
    }

    #[test]
    fn a_truncated_quoted_child_ends_before_the_next_sibling() {
        let ctx = Context::strict();
        for (size, expected) in [
            (1022, "x".repeat(1022)),
            (1023, format!("{}…", "x".repeat(1019))),
            (4096, format!("{}…", "x".repeat(1019))),
        ] {
            assert_eq!(
                render(&ctx, &Pair(&"x".repeat(size))),
                format!("\"{expected}\", next: false")
            );
        }
        assert_eq!(
            render(&ctx, &Pair("\n\"\\\t")),
            r#""\n\"\\\t", next: false"#
        );
    }

    #[test]
    fn an_owned_projection_keeps_only_the_result() {
        let ctx = Context::strict();
        let (visible, hidden) = {
            let temporary = String::from("one");
            let pair = Pair(&temporary);
            (
                project::<_, Inherit>(&ctx, &pair),
                project::<_, SensitiveMask>(&ctx, &pair),
            )
        };
        assert!(matches!(visible, Projected::Text(text) if text == "\"one\", next: false"));
        assert!(matches!(
            hidden,
            Projected::Replacement(text) if text == verona_types::secret::REDACTED
        ));
    }
}
