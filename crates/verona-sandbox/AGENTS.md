# Agent notes: verona-sandbox

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns OS confinement of local shell calls: `Settings` (the `[sandbox]`
  section) and `Sandbox` (`crates/verona-sandbox/src/lib.rs`), the write
  retry (`crates/verona-sandbox/src/escalation.rs`), the egress proxy
  (`crates/verona-sandbox/src/proxy.rs`) and the `verona-nono` worker
  (`crates/verona-sandbox/nono/`).
- Never confine the harness. The worker applies one policy and becomes
  `/bin/sh` or the host-staged packaged executable.
- Does not decide permission: modes and approval answers come from
  `verona-permissions`, path checks from `PathPolicy::check`
  (`crates/verona-permissions/src/paths.rs`), and launches go through
  `verona-exec` (`ConfinedShell`, `process::run`).

## Rules

- Fail closed. An unlisted domain is `Deny`. Use `Settings::configured`
  offline and require `Sandbox::probe` at startup (`Settings::open` does
  both). Never fall back to an unconfined shell after either step fails.
- `Ask` egress and a write retry need a live `AllowOnce` answer for this
  operation that is neither remembered nor a fallback. Match an answer to
  its operation only with `answers` (`crates/verona-sandbox/src/lib.rs`).
- Plan mode gets the read profile and no egress, bypass never widens the
  writable root, and a proxy and a retry grant never combine.
- Give `Sandbox::run_packaged` no workspace, egress or retry grant.
  Drop inherited descriptors other than the three streams.
  Check both the file and working directory before and after confinement.
- Change the worker arguments (`--verona-nono-v3-*`) in `Sandbox::bind`,
  `approved_retry`, the proxy's `open` and
  `crates/verona-sandbox/nono/src/platform.rs` together, and bump `v3`.
  Exit code 125 is a setup failure, never a denial (`likely_denial`).
- Keep `nono` out of the main workspace: it would bring
  `serde_json/preserve_order` into protocol and provider JSON.
- The proxy's `reqwest` client
  (`crates/verona-sandbox/src/proxy/destination.rs`) is the one deliberate
  exception to `HttpClient`: pinned public addresses, no proxy, no
  redirect, one attempt (its `#[expect]` reason says why).
- `Settings` is a registered section in `BUILTIN_SECTIONS`
  (`crates/verona-config/src/schema.rs`).

## Types

- The operation id is `verona_model`'s `OperationId`, which converts to the
  `verona_types::ApprovalId` of `ApprovalOutcome.id`. A domain is an exact
  lowercase `String` that `valid_domain` checks; check every new domain
  input the same way.

## Tests

- Unit tests sit in `src/`; the enforcement tests are ignored, and each
  `*_with_worker_test` runs them (Linux Landlock or macOS).
- `bazel test //crates/verona-sandbox/...`
- `bazel build --config=lint //crates/verona-sandbox/...`
- After a change to the worker or the proxy, also run
  `//crates/verona-cli:sandbox_with_worker_test`,
  `//crates/verona-core:packaged_with_worker_test` and
  `:supervised_transform_test`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
