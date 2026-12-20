# Agent notes: verona-log

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Under `crates/verona-log/src/` keep projection in `render.rs`,
  primitives in `scalar.rs` and installation in `context.rs`. Leave
  environment reads, subscribers, sinks and scrubbing to `verona-telemetry`.
- Use one table in `policy.rs` for proofs and `Classification::resolve`.
- Convert approved fields in `emit.rs`. Call native tracing once.
  Keep `log!` explicit and the bridge one-way from log to tracing.
- Parse bindings in `verona-log-macros`. Check numeric types in
  `crates/verona-log/src/number.rs` against the same visible scalar
  used by plain slots.
- Keep the wrapper list in `crates/verona-log/src/standard.rs`
  (`forwarding!`). Update the [coverage table](README.md) when a
  standard family's policy changes.

## Rules

- Require explicit opt-in, never inferred from formatting, serialization,
  errors or dereferencing. Preserve the referent's policy through wrappers.
- Require a reason to make a private value public. This promotion also
  applies in release builds. Keep sensitive values sensitive.
- Check strategy changes separately, even when restricting visibility.
  Require a reason unless the strategy stays the same or changes to mask.
  Check capabilities on defaults and requests.
- Mask any `T: Loggable` without value hooks. Propagate writer failures
  so the renderer discards partial output.
- Recurse through `Visible::child` so each value pays for a visit and
  gets its own policy. Keep replacements and escaped characters whole.
  Preserve a scalar's exact Rust width until presentation.
- Use `Policy::Sequence` for homogeneous collections. Carry byte and
  character buffer protection through references and wrappers. Check
  visibility before reading a length or starting an iterator.
- Read `current` without claiming the installation slot. Keep simulated
  disclosure local to tests. Never install a test context.
- Use `ExecutionKey` in `crates/verona-log/src/correlation.rs` only for
  hidden, opted-in identifiers. Review the versioned domain, issuer and
  component order. Never tag credentials. Mask on missing keys or failures.

## Types

- Implement [`Loggable`](../../GLOSSARY.md#logging) on the approved type.
  Use `Rules` for its declaration and `Permits` to check a typed `Request`.

## Tests

- Test policy in `crates/verona-log/tests/policy.rs`. Keep compiler
  examples beside the interfaces. Test restarts and failed entropy in
  fresh processes in `crates/verona-log/src/context/tests.rs`.
- `cargo test -p verona-log`
- `cargo test -p verona-log --all-features`
- `cargo clippy -p verona-log --all-targets -- -D warnings`
- Run `just coherence` after changing dependencies or shared vocabulary.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md) and [README.md](README.md).
