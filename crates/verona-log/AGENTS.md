# Agent notes: verona-log

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Keep approved representations and writer interfaces in
  `crates/verona-log/src/lib.rs`. Leave environment reads, subscribers,
  sinks and final scrubbing to `verona-telemetry`.
- Use the same transition table in `crates/verona-log/src/policy.rs`
  for the compiler proofs and `Classification::resolve`.

## Rules

- Require explicit opt-in. Never infer approval from formatting,
  serialization, errors or dereferencing. Preserve the referent's policy
  when borrowing or forwarding generic values.
- Require a reason to make a private value public. This promotion also
  applies in release builds. Keep sensitive values sensitive.
- Check strategy changes separately, even when restricting visibility.
  Require a reason unless the strategy stays the same or changes to mask.
  Check capabilities on defaults and requests.
- Keep full masking available for every `T: Loggable` without calling
  value hooks. Propagate writer failures so partial output can be discarded.

## Types

- Implement [`Loggable`](../../GLOSSARY.md#logging) on the approved type.
  Use `Rules` for its declaration and `Permits` to check a typed `Request`.

## Tests

- Exercise the policy table in `crates/verona-log/tests/policy.rs` and
  keep compiler examples beside the interfaces in `crates/verona-log/src/`.
- `cargo test -p verona-log`
- `cargo clippy -p verona-log --all-targets -- -D warnings`
- Run `just coherence` after changing dependencies or shared vocabulary.

See also [REVIEW.md](REVIEW.md) and [GLOSSARY.md](GLOSSARY.md).
