# Agent notes: verona-sandbox

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns OS confinement of local shell calls: `Settings` (the `[sandbox]`
  section) and `Sandbox` (`crates/verona-sandbox/src/lib.rs`), the write
  retry (`crates/verona-sandbox/src/escalation.rs`), the egress proxy
  (`crates/verona-sandbox/src/proxy.rs`) and the `verona-nono` worker
  (`crates/verona-sandbox/nono/`).
- Never confines the harness. Only the worker applies a policy, once, and
  then becomes `/bin/sh`.
- Does not decide permission: modes and approval answers come from
  `verona-permissions`, path checks from `PathPolicy::check`
  (`crates/verona-permissions/src/paths.rs`), and launches go through
  `verona-exec` (`ConfinedShell`, `process::run`).

## Rules

- Fail closed. An unlisted domain is `Deny`, and invalid settings or a
  failed probe are errors (`Settings::open`), never an unconfined shell.
- `Ask` egress and a write retry need a live `AllowOnce` answer for this
  operation that is neither remembered nor a fallback. Today
  `bind_egress` and `approved_retry` take the operation as `&str` and
  compare it with the answer's id as text (#779, then #780).
- Plan mode gets the read profile and no egress, bypass never widens the
  writable root, and a proxy and a retry grant never combine.
- Change the worker arguments (`--verona-nono-v2-*`) in `Sandbox::bind`,
  `approved_retry`, the proxy's `open` and
  `crates/verona-sandbox/nono/src/platform.rs` together, and bump `v2`.
  Exit code 125 is a setup failure, never a denial (`likely_denial`).
- Keep `nono` out of the main workspace: it would bring
  `serde_json/preserve_order` into protocol and provider JSON.
- The proxy's `reqwest` client
  (`crates/verona-sandbox/src/proxy/destination.rs`) is the one deliberate
  exception to `HttpClient`: pinned public addresses, no proxy, no
  redirect, one attempt (#749 adds the reason comment).
- `Settings` is a registered section in `BUILTIN_SECTIONS`
  (`crates/verona-config/src/schema.rs`). Today it is not, so a documented
  `[sandbox]` table draws an unknown-key warning (#732).

## Types

- The operation id is `&str` until #779, and its match with
  `ApprovalOutcome.id` compares text until #780. A domain is an exact
  lowercase `String` that `valid_domain` checks; check every new domain
  input the same way.

## Tests

- Unit tests sit in `src/`; the enforcement tests are ignored and need
  `VERONA_TEST_NONO`.
- `cargo test -p verona-sandbox`
- `cargo clippy -p verona-sandbox --all-targets -- -D warnings`
- `just ci` neither builds nor lints `nono/`. After a change to
  `crates/verona-sandbox/nono/` or the proxy, run
  `bash crates/verona-sandbox/tests/check.sh` (Linux Landlock or macOS);
  CI's test job runs it.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
