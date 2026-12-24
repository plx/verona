# Review notes: verona-log

Apply the [root checklist](../../REVIEW.md) first. Follow
[the contributor checks](../../docs/logging.md#check-the-change).

- Which information can an implementation reveal, including structure,
  lengths and equality? Check each representation against the type's
  declared policy. Keep credentials and raw content out of `Loggable`.
- Can a caller change policy through a reference, alias, generic parameter
  or transparent wrapper? Check the effective policy, including a hidden
  strategy on a public value. A reason never grants a missing capability.
- Does deriving a public structure keep child policies independent?
  Try a skipped unloggable generic and a hidden view with a counted
  extraction. Check a promoted newtype, an existing correlation domain
  and rejection of a fresh encoder around a sensitive field.
- Does the compiler reject a forbidden request even with logging disabled?
  Check a compiling neighbor for each failure. Compare both axes against
  the written rules across all 1,296 cases, including invalid defaults.
- Can callers construct a writer, read partial output or inspect the value
  while masking it? A placeholder must be constant across instances.
  For correlation check versioned domains, issuer boundaries, failed
  encoders and the risk of matching guesses across sessions.
- Can a key escape, be configured or survive into another process?
  Check two launches, no encoder call with an inherited or missing key
  and one warning opportunity on entropy failure.
- Does the first use leave the host free to install strict privacy once?
  Try a race with independent callers. Check the actual release build
  with all features as well as the default debug build.
- Can a second setup read the disclosure switch or run a warning hook?
  Require the strict fallback throughout a blocked first warning. Keep
  `__private::install_for_cli` exclusive to telemetry's standalone path.
- What reaches the first observer before scrubbing? Check level, target,
  source location, native JSON counts, disabled and repeated bindings,
  and the reserved `verona_types::CONTENT_TARGET` prefix. Check plain
  log and global bridging in separate processes. Neither `tracing/log`
  nor `tracing/log-always` may enter the feature graph.
- Is the result owned, even for borrowed temporaries? Check native
  scalars, a failed child whose parent ignores the failure, complete
  replacements near both byte limits and bounded visits for empty and
  hidden children. Check escaping with a visible sibling after truncation.
- Do all occurrences of a binding use one projection? Check a mismatched
  `Numeric` implementation, signed widths, a literal with controls and
  a repeated marker at the message limit. Exercise the offline compiler
  fixtures under `crates/verona-log/tests/ui` with a renamed dependency.
- Can a late setter select another key, coerce a newtype to its public
  referent or expose a raw handle? Observe creation and updates before
  scrubbing. Verify parent IDs under overlapping registries, cancellation
  before the first poll and final close on another worker. Exercise the
  first unobserved root in a fresh process.
- Does a call site of `Span::silent` cover only the dependency that logs
  the value, and does the PR say which diagnostics are lost? Keep the one
  registered dispatcher in `src/span/silent.rs`. `Dispatch::none` can turn
  a callsite off for the whole process
  (`silent_work_logs_nothing_and_leaves_its_callsites_on`).
- For a new integration, check a consumer with only that feature and
  another with the type available but the feature absent. Compare the
  native scalar and formatted value. For model labels, check a wrong
  provider, user-configured name and the `unknown` fallback in both modes.
- Does a byte or character buffer stay opaque through each supported
  wrapper and in development? Compare it with a single public count and
  an ordinary collection in `crates/verona-log/tests/standard.rs`.
- Check that pairs retain repeated masked keys and never become dynamic
  fields. Look for unbounded conversions, scans of sparse tables, hidden
  comparisons, I/O and implicit clock reads. See the
  [limits](README.md#what-a-collection-reveals).
