# Standard values in Verona logs

The table covers the standard library on Rust 1.98 (minimum) and 1.100.1
(workspace toolchain). A type needs an explicit `Loggable` implementation.
Hidden values use a full mask unless a forwarded policy selects
another replacement. `render` uses the same policy for borrowed values.

| Family | Approved representation and exposure |
| --- | --- |
| `()`, `bool`, signed and unsigned integers, `f32`, `f64` | Public. Unit renders as `()`. Other values keep their Rust type until formatting, including 128-bit integers and pointer-sized counts. Floats use Rust formatting, including `NaN`, `inf` and `-inf`. |
| All integer `NonZero` types | Forward the corresponding primitive, including its sequence treatment. |
| `str`, `String`, `char` | Private, even a static string. Visible nested strings and characters are quoted. |
| `OsStr`, `OsString`, `CStr`, `CString`, `Path`, `PathBuf` | Private. Decode a bounded prefix of encoded bytes as lossy UTF-8. No path lookup. |
| `IpAddr`, `SocketAddr` and their IPv4 and IPv6 forms | Private numeric addresses. No name resolution. |
| `Duration`, `SystemTime` | Public unsigned nanoseconds for durations. Private signed nanoseconds relative to the Unix epoch for wall-clock times. |
| `Instant` | Excluded. Pass an explicitly measured duration. Rendering never reads a clock. |
| `&T`, `&mut T`, `Box`, `Rc`, `Arc`, `Cow`, `Wrapping`, `Saturating`, `Reverse` | Forward the exact policy, capabilities, representation and sequence treatment. Both `Cow` variants use the borrowed form. |
| `Option`, `Result`, tuples through arity 12, `Bound`, `std::ops` and `std::range` ranges | Public structure. Log each present field or endpoint under its own policy. A range is never advanced. |
| Arrays, slices, `Vec`, `VecDeque`, `LinkedList`, `BinaryHeap`, `BTreeSet`, `HashSet` | Public structure except for opaque buffers. Elements retain their own policies. |
| `BTreeMap`, `HashMap` | Public sequence of key-value pairs. Apply both child policies. Keep all pairs up to the limit, even when their keys render identically. |
| `io::ErrorKind`, `io::Error` | Public kind description and optional raw OS code only. Never format error payloads or follow sources. |
| Other errors, files, sockets, locks, guards, channels, raw pointers, closures, iterators and futures | No general implementation. Use an explicit, reviewed summary when needed. |
| Credentials, raw prompts, tool payloads and arbitrary external types | Excluded by default. Use only approved counts or summaries. |

## What a collection reveals

A sequence of `u8`, `i8`, `u16` or `char` is sensitive. The entire value
produces one `[REDACTED]` even when empty, borrowed, wrapped, nested in
another sequence or rendered with development disclosure. A single `u8`
can still be a public count. Re-encoding bytes as larger integers or
splitting them into individual fields loses this protection.

Structural rendering reveals variants, presence, order and length up to
the traversal limits. For example, `Some([REDACTED])` reveals that a value
was present. Hide the enclosing value if this matters. Keys are values,
never field names. The renderer uses each collection's iteration order
without sorting. Hash tables and heaps give no stable order.

Each collection contributes at most 16 entries. A map pair counts as one
entry and both of its fields also consume visits. The whole projection
shares a six-level limit, 1,024 visits and 8,192 bytes. A text value has
1,024 bytes including escapes. A local cut allows later siblings. A
whole-message cut ends in `…` and can omit closing punctuation.

On visible hash tables the renderer skips iteration above a reported
capacity of 1,024 and shows `[…]`. The item and visit limits are strict.
The capacity check only reduces scan work. After deletions, the standard
library may report a small capacity while its iterator still scans many
empty buckets. Use a count for a potentially large sparse table when
latency matters.

## Derive an approved representation

`#[derive(Loggable)]` opts a type into logging. Review the structure
first. By default a struct or enum exposes its name or variant, field
labels and included values under their individual policies. A private
parent hides the whole structure in strict mode. Making the parent public
leaves its children protected. A skipped field contributes no label,
value or trait bound. Skipping every payload still reveals the variant.

```rust
use verona_log::{Context, Loggable, render};

#[derive(Loggable)]
struct Retry<T> {
    attempt: u32,
    path: String,
    #[loggable(sensitive)]
    detail: String,
    #[loggable(skip)]
    response: T,
}

let retry = Retry {
    attempt: 2,
    path: "src/lib.rs".to_owned(),
    detail: "synthetic detail".to_owned(),
    response: std::io::Cursor::new(vec![1, 2, 3]),
};
assert_eq!(
    render(&Context::strict(), &retry),
    "Retry { attempt: 2, path: [REDACTED], detail: [REDACTED] }"
);
```

A one-field tuple struct is transparent by default. It forwards the
field's policy and visible representation. Use `#[loggable(structural)]`
to show the wrapper and apply child policy, including for a recursive
newtype. Use `#[loggable(transparent)]` on a one-field named struct to
forward instead. Put transparent overrides on the type. The approved
writer runs once, so an intentional promotion also works for a string.

```rust
use verona_log::{Context, Loggable, render};

#[derive(Loggable)]
#[loggable(public, reason = "Only these two protocol labels are constructed")]
struct Protocol(&'static str);

let protocol = Protocol(if cfg!(unix) { "unix" } else { "tcp" });
assert_eq!(render(&Context::strict(), &protocol), protocol.0);
```

Choose one visibility (`public`, `private` or `sensitive`) and optionally
one replacement (`mask`, `placeholder` or `correlate`). A field or
transparent override checks both changes as a logging request would.
Use a nonblank literal `reason` to justify making private data public
or changing to an informative replacement. Promotion applies in release
builds too. Sensitive data stays sensitive. Generic declarations require
the relevant bounds where the implementation is used.

A transparent ID can introduce a reviewed `CorrelationInput` for a
private string by declaring `#[loggable(sensitive, correlate, reason =
"Link retries for one request")]` and implementing the encoder. A
sensitive inner value can only forward its existing encoder. Repeating
a strategy keeps its domain or placeholder. Supply a new fixed sentinel
with `Placeholder` when declaring a new placeholder strategy. Structural
derives never compute tags from their fields.

Use `log_view!` for a borrowed summary of a foreign type. The constructor
borrows the source. Only the named expressions are evaluated, as the
renderer visits them. Keep extractions bounded and free of side effects.

```rust
use verona_log::{Context, log_view, render};
use std::io::Cursor;
log_view! {
    struct Position<'a>(&'a Cursor<Vec<u8>>);
    fields(cursor) { offset = cursor.position() }
}
let data = Cursor::new(vec![41, 42, 43]);
assert_eq!(render(&Context::strict(), &Position::new(&data)), "Position { offset: 0 }");
```

For a custom representation implement `Loggable::write_visible`, use
`Visible::child` for every nested value and propagate each error. The
writer, any encoder and assertions about a value's origin are trusted.
Review them alongside the call sites. Implement `Numeric` explicitly
only for a representation that writes one scalar of the promised type.

## Create and move a span

A span reports an interval under a literal name. Its initial fields use
the same policies as event fields. Declare any late fields by type. They
start empty and occupy the same key space as the initial values. Omit a
write when no value was reported.

```rust
use verona_log as vl;

let attempt = 2_u32;
let root = vl::span!(parent: None, INFO, "session");
let (work, update) = vl::span!(parent: &root, DEBUG, "retry_wait";
    attempt, elapsed_ms: u64, detail: sensitive!(str));
let report: vl::Late<u64> = update.elapsed_ms;
report.record(&45);
update.detail.record("diagnostic");
work.in_scope(|| vl::debug!("finished"));
```

Pass the exact declared type to `record`. A newtype cannot implicitly
dereference to a different policy. Use explicit conversions only after
reviewing what they disclose. For a late declaration with a type or
array length generated by a macro, use a type alias or named constant.
Keep side effects outside logging expressions. Disabled spans skip the
initial fields and all projection hooks. Ordinary method arguments such
as the value passed to `record` still evaluate.

Without `parent:` the current span is the parent. An explicit handle
selects its original dispatcher before the subscriber decides whether to
enable this span. Use a synchronous expression for each initial field in
that closure. A disabled parent has no ID. Each setter keeps the span
open, including across a worker move.

Capture `Span::current()` on the originating thread. Use `in_scope` for
synchronous work and `instrument` for a future. The future restores the
dispatcher and enters the span on every poll and during cancellation.
Between polls it holds no guard. An empty handle restores the dispatcher
without changing its active span. It still runs the work.

```rust
use verona_log::Span;

async fn serve() {
    let current = Span::current();
    let task = current.instrument(async { 7 });
    drop(current);
    assert_eq!(task.await, 7);
}
```

For a cold root shared with scoped subscribers, check
`Span::has_subscriber()` before invoking `span!`. Return `Span::none()`
on an unobserved worker so its first use cannot register a disabled
callsite for the observing worker. This check only avoids registration.
The native callsite still checks its complete field set.
