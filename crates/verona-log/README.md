# Write a checked event

Use the `verona-log` dependency for calls, derives and borrowed views.
The macros check every binding at compile time, including disabled sites.
The first observer receives the approved message and fields. The final
line scrubber in `verona-telemetry` provides additional protection for
known credentials.

```rust
use verona_log as vl;

let attempt = 7_u16;
let seconds = 1.25_f64;
let mode = "tcp";
let account = "example";
vl::debug!("attempt {attempt:03} took {seconds:.2}s", attempt, seconds);
vl::debug!("selected {mode}", public!(mode, "Only tcp or unix"));
vl::event!(target: "transport", WARN, "retry {attempt} ({attempt:04X})", attempt;
    status = 429_u16, sensitive!(account));
```

Use `trace!`, `debug!`, `info!`, `warn!` or `error!` for a fixed level.
`event!` takes the level explicitly. An optional literal `target:` comes
first. By default the target is the calling module. The raw content
target prefix is reserved. In Verona, reserve `log!` for reviewed bridge
fixtures. It takes the same level and message as `event!` without fields.
Global setup bridges log records to tracing. A scoped tracing subscriber
alone cannot receive plain log records.

## Start with a protected event

Give the operator a useful cause even when a path is hidden. Keep the
path, error and count in their original types. The checks below run under
`bazel test //crates/verona-log:doc_tests` without installing a subscriber.

```rust
use std::io;
use std::path::Path;
use verona_log as vl;

let attempt = 2_u16;
let path = Path::new("fixture-only.txt");
let cause = io::Error::new(io::ErrorKind::PermissionDenied, "fixture-only detail");
vl::info!("read started");
vl::warn!("read attempt {attempt:03} failed", attempt;
    retry = attempt, path, cause, will_retry = false);

let strict = vl::Context::strict();
assert_eq!(vl::render(&strict, &path), "[REDACTED]");
assert_eq!(vl::render(&strict, &cause), cause.kind().to_string());
```

A strict observer gets the message `read attempt 002 failed`, the
number `2`, a mask for `path`, the error kind and a boolean. Only the
message slot pads the number. An OS error can also report its numeric
code. The error payload stays out of both modes. Keep the original error
for the caller. For an application error, match on its variants to select
a fixed category. Never log a formatted chain.

## Protect a newtype

An account name must stay hidden even on a development terminal. Declare
that policy once on its owner and pass the wrapper to every event.

```rust
use verona_log as vl;

#[derive(vl::Loggable)]
#[loggable(sensitive)]
struct Account(String);

let account = Account("fixture-only".into());
vl::info!("account selected"; account);
assert_eq!(vl::render(&vl::Context::strict(), &account), "[REDACTED]");
```

Trying to expose this field produces E0277. Look for `logging policy`,
`does not permit` and the type `Account`. A reason cannot make a
sensitive field public.

```compile_fail,E0277
use verona_log as vl;

#[derive(vl::Loggable)]
#[loggable(sensitive)]
struct Account(String);

let account = Account("fixture-only".into());
vl::info!("account selected"; public!(account, "Identify the account"));
assert_eq!(vl::render(&vl::Context::strict(), &account), "[REDACTED]");
```

Use the first form. Extracting `account.0` would lose the wrapper's
policy. Even a trusted wrapper cannot protect a string copied earlier.

## Messages and fields

Use one string literal, including a raw literal. Double braces print
literal braces. Bind each name explicitly before the semicolon. `name`
borrows a local, and `name = expression` supplies a value under that name.
Use `{type}` for `r#type`. After the semicolon each binding is a separate
structured field. Give every binding a distinct name. Use a local for a
value needed by both a slot and a field.

An enabled call evaluates each binding once in source order. Repeated
slots share one projection. Disabled calls skip the bindings. A later
filter can still discard the event. Keep side effects outside the call.

| Slot | Accepted presentation |
| --- | --- |
| `{n}` | The type's approved text or hidden replacement |
| `{n:4}`, `{n:04}` | A literal minimum width from 1 to 64, with optional zero padding |
| `{n:b}`, `{n:o}`, `{n:#08x}`, `{n:04X}` | Integer bases, optional `#` prefix and width |
| `{t:.2}`, `{t:06.2}` | Float precision from 0 to 16, with optional width |

Numeric directives require an approved numeric type even for masked
values. Every hidden occurrence gets the same replacement without
padding. Dynamic widths, implicit captures and arbitrary formatting
traits are rejected. Slot formatting leaves structured fields alone.
Tracing receives native booleans, signed and unsigned counts and finite
floats. Integers outside both 64-bit ranges use decimal text. Nonfinite
floats use `NaN`, `inf` or `-inf`.

## Choose what to disclose

Use the declared policy unless this call has a specific reason to change
it. A modifier belongs to one binding. Never nest modifiers. A single
identifier inside a modifier also supplies the binding name.

| Request | Effect |
| --- | --- |
| `private!(n)` | Hide in strict mode. Eligible development disclosure can show the approved value. |
| `sensitive!(n)` | Mask in every mode. |
| `public!(mode, "Only tcp or unix")` | Approve a private value in every build, including release. |
| `fallback!(id, mask)` | Change the hidden replacement and keep visibility. |
| `sensitive!(id, correlate, "Join retries for one request")` | Hide the value and use a process-local tag when the type supports it. |

The optional strategy (`mask`, `placeholder` or `correlate`) precedes the
reason. `fallback!` requires a strategy. Changing to an informative
replacement or promoting private data requires a nonblank literal
reason. A reason cannot grant a missing capability or promote a
sensitive value. Name the invariant that holds for every possible input
and where it is enforced. For example, a match with only the literal
outputs `tcp` and `unix` cannot forward a supplied hostname. A reason
like “useful for debugging” says nothing about the source or exposure.
The reason is absent from runtime metadata, messages and fields.

For a strict host call `install_strict()` once, independently of the
subscriber. `current()` returns a strict fallback before installation.
Tags need a reviewed `CorrelationInput`, a versioned domain, a live
process key and at least one component. The 1,024-byte input budget
includes eight bytes per component length. Missing entropy, a failed
encoder or an overrun yields a mask. The host can take the fixed
entropy warning once with `take_correlation_warning()`.

Use tags only when revealing equality within one process is acceptable.
The same input can be linked across sessions and observers. A restart
changes the key. The public trace IDs in the table below can be linked
across processes too. Never tag credentials, content or a small set of
guessable values.

Development disclosure needs debug assertions, the nondefault
`dev-disclosure` feature and an explicit standalone CLI startup decision.
Only `VERONA_LOG_PRIVATE=1` on a trusted stderr terminal is eligible,
before installing any other default dispatcher. A file, redirected
stderr or service stays strict. The CLI must warn before disclosure.
Every observer in the process can then receive private values.
Sensitive fields still hide their plaintext.

Review literal text, manual representations and borrowed extractions.
A compiler cannot recover a lost type or tell that a label contains
private data. Keep credentials and raw prompts, replies and tool data
out of the call, even under a mask. The raw emitter and switch were
retired in #908. Use `verona_telemetry::init::ContentSummary::new` at
the telemetry boundary for byte and line counts. The sink scrubber is
a separate safeguard. Dependency output can bypass these type checks.

## Test a projection

`render` and `render_as!` use the same checked projections as dispatch.
Enable `test-support` on a test dependency for `TestContext` and
`render_message!`. These contexts are local and cannot be installed.

```rust
use verona_log as vl;

let strict = vl::Context::strict();
let n = 42_u16;
assert_eq!(vl::render(&strict, &n), "42");
assert_eq!(vl::render_as!(strict, sensitive!(n)), "[REDACTED]");
#[cfg(feature = "test-support")]
{
    let local = vl::TestContext::strict_with_key([7; 32]);
    assert_eq!(vl::render_message!(local, "{n} ({n:04X})", n), "42 (002A)");
    assert_eq!(vl::render_message!(local, "{n:#08x}", sensitive!(n)), "[REDACTED]");
}
```

Run `cargo test -p verona-log --test ui --all-features`
for the independent renamed consumer, including both compiler actions
(`check` and `build`). It observes raw records, events, span creation and
late writes before scrubbing. The same checks reject an unmasked
synthetic value and a missing public field.
`bazel test //crates/verona-telemetry/...` exercises the actual writers.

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

## Reviewed metadata

A consumer declares each optional integration on its `verona-log`
dependency. None is enabled by default. Importing a type from another
crate grants no logging policy. Cargo can unify features between
dependents, so test each consumer on its own.

| Feature | Values | Projection |
| --- | --- | --- |
| Always | `BaselineTokens`, `BilledTokens`, `ByteSize`, `Millis`, `Secs` | Public `u64` counts in the declared unit. Keep the unit in the field name. |
| Always | `BlockIndex`, `SummaryPartIndex` | Public `u32` indices. Tracing widens unsigned fields to `u64`. |
| Always | `PermissionMode`, `ReasoningEffort` | Public canonical enum spellings. |
| Always | `ProviderId`, `ModelId` | Private arbitrary text, including names of built-ins. |
| Always | `ModelLabels::provider()`, `ModelLabels::model()` | Public reviewed labels with `unknown` fallback. |
| `model-ids` | `SessionId`, `AttemptId`, `ScopeId`, `InvocationId`, `OperationId` | Public canonical prefixed IDs for linking traces across resume. They can reveal creation time. Other IDs require their own review. |
| `http` | `StatusCode`, `Version` | Public numeric `u16` status and fixed HTTP version spelling. An unfamiliar version gives `unknown`. |
| `http` | `Method` | Public GET, HEAD, POST, PUT, DELETE, CONNECT, OPTIONS, TRACE, PATCH and QUERY. Every other spelling is a private child, even under a public parent. |
| `http` | `http::Error` | Public category for an invalid method, status, URI, header name or value, too many headers, or `unknown`. No source text. |
| `uuid` | `Uuid` | Private with fixed `<uuid>` replacement. When visible, lowercase with hyphens. No correlation domain. |

`ModelLabels::new(&provider, &model)` checks the pair against the
explicit list in `src/labels.rs`, reviewed against the 78 names bundled
on 2026-12-22. Both inputs are limited to 64 bytes for lookup. It keeps
only static spellings. A recognized provider paired with a different
provider's model keeps its name and gets `unknown` for the model. Without
a recognized provider, both fields are `unknown`. Use `ModelLabels::UNKNOWN`
for missing resolution. Pass the typed labels to checked fields.

The check only approves spellings. Choosing a built-in pair in a project
yields those same labels. Endpoint overrides, aliases and catalog refreshes
cannot add names. Even in development, rejected text cannot be recovered
from the labels. Use the original IDs for routing, storage and accounting.

The feature tests use independent renamed consumers. Run
`cargo test -p verona-log --features http,model-ids,uuid --test ui` to
exercise each feature in isolation, with none and with all three. They
also reject headers, requests, URIs, URLs, arbitrary JSON, unreviewed IDs
and the shared secret. Credential and snapshot key types stay outside
the facade. Approval for local logging does not grant export permission.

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

A dependency can log a value that Verona keeps out of its own calls, such
as a URL with a token. Run the call under `Span::silent()`, through
`in_scope` or `instrument`. It discards every event and span of that work,
at every level and for every subscriber, so its diagnostics are lost too.
It doesn't cover a task or thread that the work starts, a span created
elsewhere that the work enters, or a `log` record that goes to a plain
logger. Afterwards the same callsites log as before.

## Measure the cost

These are local observations on an Apple M4 Max running macOS 27.2.1
arm64 with Rust and Cargo 1.100.1. The optimized bench profile uses
default features and strict privacy. Run from the workspace root with
the locked dependencies cached.

```sh
cargo bench --offline --locked -p verona-log --bench timing --bench allocations
cargo bench --offline --locked -p verona-log --bench timing --bench allocations -- --reverse
python3 crates/verona-log/benches/compile.py --samples 6
```

A scoped subscriber consumes the same literal message and one typed field
on each enabled call. Native tracing receives the approved field prepared
before the loop. The facade pays to project the input each time. These
measurements stop at the visitor, before formatting or writing a line.

Timing columns show the median nanoseconds per call and the range of
batch averages. Ten processes alternated which emitter ran first, with
1,024 warmup calls and 500,000 measured calls per site. Four separate
allocation runs of 10,000 calls agreed exactly. Native tracing made no
allocation requests in this setup. The final columns describe the facade.
Bytes count requests including growth during reallocation. They do
not measure peak memory.

| Field | Native ns | Checked ns | Allocations | Reallocations | Bytes requested |
| --- | ---: | ---: | ---: | ---: | ---: |
| Disabled | 0.39 (0.26–0.77) | 0.39 (0.26–0.39) | 0 | 0 | 0 |
| Public `u64` | 9.6 (9.5–18.0) | 58 (53–63) | 1 | 0 | 8 |
| Masked string | 9.9 (9.8–10.3) | 63 (60–65) | 1 | 0 | 8 |
| Tagged ID | 9.8 (9.8–9.9) | 368 (362–416) | 2 | 1 | 44 |
| Bounded tuple | 9.8 (9.8–10.5) | 977 (887–1,118) | 18 | 4 | 264 |

Disabled measures the warm `DEBUG` level check under an `INFO` filter.
At that scale the useful checks are zero argument evaluations, deliveries
and allocations. The tuple contains a private string and an array of 32
indices. Only the first 16 indices render. A count is cheaper when the
entries are unnecessary. The limits above bound output and visits.
Custom code and sparse table scans can still take time.

The compile comparison alternates two small consumers over six rounds.
Each call formats a number and carries a count and masked string. The
native version uses tracing's own message formatting and a prepared
marker. The facade receives an ordinary string. Each measurement includes
Cargo and linking with four build jobs, the dev profile, debug info off
and incremental compilation off. A fresh target builds all dependencies.
Each warm build compiles a new binary and verifies that Cargo reused the
dependencies.

| Build | Native seconds | Checked seconds |
| --- | ---: | ---: |
| Fresh target, one site | 2.358 (2.117–2.848) | 5.314 (5.155–6.980) |
| Warm, one site | 0.134 (0.130–0.299) | 0.189 (0.180–0.303) |
| Warm, 64 sites | 0.244 (0.238–0.352) | 0.360 (0.342–0.495) |

These medians and ranges describe one machine and workload. They do
not set a threshold for CI or predict the cost of rebuilding a workspace
that already depends on some of these libraries.
