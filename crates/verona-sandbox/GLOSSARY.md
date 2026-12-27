# Glossary: verona-sandbox

Shared terms, including
[operation and approval ids](../../GLOSSARY.md#operation-approval-and-command-ids),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Worker**: `verona-nono`, a separately built program (`Settings.worker`,
  `crates/verona-sandbox/src/lib.rs`) that applies the OS policy (macOS
  Seatbelt, or Linux Landlock ABI 3 or later) and then becomes `/bin/sh`
  or one staged packaged executable.
  The harness never confines itself. `Settings::configured` checks the
  launcher offline. `Sandbox::probe` runs the worker before a session
  opens. `Settings::open` combines both steps.
- **Sandbox**: `Sandbox`, the checked launcher for one workspace root, which
  it pins by device and inode. `Settings` is the `[sandbox]` section, a
  registered section that the CLI reads from host settings.
- **Binding**: `Sandbox::bind` returns the `ConfinedShell`
  (`crates/verona-exec/src/shell_tool.rs`) for one shell call. Plan mode
  gets the worker's read profile and every other mode its write profile.
- For a **packaged helper**, `Sandbox::run_packaged` binds only a staged
  executable and a fresh empty directory in addition to the system
  runtime. No workspace, network or retry grant accompanies it.
- **Network rule**: `NetworkRule` (`allow`, `ask`, `deny`) for one exact,
  lowercase domain in `Settings.network`; an unlisted domain is `deny`.
  Domains are `String`s that `valid_domain` checks in
  `Settings::configured`.
- **Egress**: one approved domain for one shell call, never in plan mode.
  `Sandbox::bind_egress` attaches a proxy that serves HTTP on a private Unix
  socket and forwards only `GET` and `HEAD` to that domain, over HTTPS, at
  public addresses, without redirects (`crates/verona-sandbox/src/proxy.rs`).
- **Write grant and retry**: `WriteGrant`
  (`crates/verona-sandbox/src/escalation.rs`), the one directory in
  `retry_write_root`. `Sandbox::write_offer` offers it for a call that ran
  with the plain write profile, and `Sandbox::approved_retry` adds it to a
  new binding only after a live `AllowOnce` answer. `likely_denial` reads
  the exit code and output as a hint, never as authority.
- **Approval match**: `bind_egress` and `approved_retry` accept an answer only
  when `ApprovalOutcome.id` is the `ApprovalId` of the `OperationId`
  (`answers`, `crates/verona-sandbox/src/lib.rs`). The scheduler makes
  approval ids with the same conversion.
