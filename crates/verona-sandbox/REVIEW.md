# Review notes: verona-sandbox

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-sandbox`.

- The harness never confines itself. Only the `verona-nono` worker applies an
  OS policy, once, and then becomes `/bin/sh` or a packaged program.
  The `nono` crate stays out of
  the main workspace, because it would bring `serde_json/preserve_order` into
  protocol and provider JSON (`nono/Cargo.toml`). ([lib.rs](src/lib.rs))
- `nono/` is its own Cargo workspace, with its own `Cargo.lock` and
  `[workspace.dependencies]`, outside `members = ["crates/*"]`. A change to
  `nono/` or `src/proxy*` passes `bazel test //crates/verona-sandbox/...`,
  which builds and tests the worker and then runs the ignored enforcement
  tests here, and `//crates/verona-cli:sandbox_with_worker_test`,
  `//crates/verona-core:packaged_with_worker_test` and
  `//crates/verona-core:supervised_transform_test`, which run those of the
  callers. `just ci` includes them all, and CI runs them on Linux and macOS.
  `just audit` runs `cargo deny` on `nono/` separately.
- The worker is installed apart from the CLI, so the harness and worker
  arguments (`--verona-nono-v3-probe`, `-read`, `-write`, root, device and
  inode, then `--proxy` or `--retry-write`) change together in `Sandbox::bind`,
  `approved_retry`, the proxy's `open` (`src/proxy.rs`) and
  `nono/src/platform.rs`, and a change bumps `v3` so that an older worker fails
  the probe. Exit code 125 means setup failed; `likely_denial` never reads it
  as a denial.
- The separate `--verona-nono-v3-package` invocation checks the private
  directory and staged executable before and after confinement. Verify
  that `isolate_stdio` drops inherited descriptors before execution
  with the open-file control in `nono/tests/enforce.rs`. The worker
  grants neither workspace access nor a proxy or write retry. Keep
  `src/package.rs` and `nono/src/platform.rs` in sync and exercise both
  profiles through `//crates/verona-sandbox/nono:enforce_test` and
  `//crates/verona-sandbox:package_with_worker_test`.
- The sandbox fails closed. An unlisted domain is `Deny`. Egress for `Ask` and
  a write retry each need a live `AllowOnce` answer for this operation that is
  neither remembered nor a fallback. Plan mode gets the read profile and no
  egress, bypass never widens the writable root, and a proxy and a retry grant
  never combine. Invalid settings or a failed probe are errors
  (`Settings::open`), never an unconfined shell. `answers` (`src/lib.rs`)
  matches an answer to its operation with `ApprovalId::from`, not by comparing
  strings, for both `bind_egress` and `approved_retry`.
- The workspace root and the retry directory are pinned by canonical path,
  device and inode, and the worker checks them again before and after it
  installs the policy. The worker path is absolute and outside the workspace.
  No command output or tool argument chooses a grant (`write_offer`).
- The proxy forwards only `GET` and `HEAD` with an origin-form path and one
  `Host` equal to the granted domain, and builds a new request, so no header,
  body or credential from the command passes. It resolves the domain once,
  requires every address to be public on port 443, pins them, follows no
  redirect and does not retry. Its `reqwest` client is the deliberate exception
  to `HttpClient`, and its `#[expect(clippy::disallowed_methods)]` says why.
- `Settings` is the `[sandbox]` section, registered in `BUILTIN_SECTIONS`
  (`crates/verona-config/src/schema.rs`). ([GLOSSARY.md](GLOSSARY.md))
