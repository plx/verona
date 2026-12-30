# Agent notes: verona-log

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Under `crates/verona-log/src/` keep projection in `render.rs`,
  primitives in `scalar.rs` and installation in `context.rs`. Leave
  environment reads, subscribers, sinks and scrubbing to `verona-telemetry`.
- Use one table in `policy.rs` for proofs and `Classification::resolve`.
- Convert fields in `emit.rs`. Call tracing once. Bridge only log to tracing.
- Bind `Late` to its original span, key, type and policy in `span.rs`.
  Restore the dispatcher for creation, work, updates and drop. Keep
  native spans and guards private. Discard events in `span/silent.rs`.
- Parse bindings in `verona-log-macros`. Check numeric types in
  `crates/verona-log/src/number.rs` against the same visible scalar
  used by plain slots.
- List wrappers in `standard.rs` (`forwarding!`). Review IDs individually
  in `model_ids.rs` and label pairs in `labels.rs` (`APPROVED`). Update
  the [coverage table](README.md) with every policy change.

## Rules

- Require explicit opt-in. Apply transparent overrides once in
  `crates/verona-log/src/policy/transparent.rs`. Preserve the inner
  restrictions, identity domain and sequence rule.
- Require a reason to make a private value public. This promotion also
  applies in release builds. Keep sensitive values sensitive.
- Check strategy changes separately, even when restricting visibility.
  Require a reason unless the strategy stays the same or changes to mask.
  Check capabilities on defaults and requests.
- Mask any `T: Loggable` without value hooks. Propagate writer failures
  so the renderer discards partial output.
- Recurse via `Visible::child`. Reserve `Child` before view extraction.
  Keep replacements and `verona_types::log_escape` output whole.
  Preserve scalar widths.
- Use `Policy::Sequence` for homogeneous collections. Carry byte and
  character buffer protection through references and wrappers. Check
  visibility before reading a length or starting an iterator.
- Keep `current` strict during installation and after failure. Reserve
  `install_for_cli` for telemetry. Never install a test context.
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
- Run `just coherence` and `just logging-tests` for isolated consumers.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md) and [README.md](README.md).
