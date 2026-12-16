# Glossary: verona-sandbox

Shared terms, including
[operation and approval ids](../../GLOSSARY.md#operation-approval-and-command-ids),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Worker**: `verona-nono`, a separately built program (`Settings.worker`,
  `crates/verona-sandbox/src/lib.rs`) that applies the OS policy (macOS
  Seatbelt, or Linux Landlock ABI 3 or later) and then becomes `/bin/sh`.
  The harness never confines itself. `Settings::open` probes the worker
  before a session opens.
- **Sandbox**: `Sandbox`, the checked launcher for one workspace root, which
  it pins by device and inode. `Settings` is the `[sandbox]` section. The
  CLI reads it, but it is not a registered section, so a `[sandbox]` table
  draws an "unknown configuration key" warning; {{KEY:config-sections}}
  registers it.
- **Binding**: `Sandbox::bind` returns the `ConfinedShell`
  (`crates/verona-exec/src/shell_tool.rs`) for one shell call. Plan mode
  gets the worker's read profile and every other mode its write profile.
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
- **Approval match**: `bind_egress` and `approved_retry` accept an answer
  only when `ApprovalOutcome.id` equals the operation id's text, passed as
  `&str`. The scheduler mints approval ids that way;
  {{KEY:engine-boundary-ids}} types both ids at this boundary.
