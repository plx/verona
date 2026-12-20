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
