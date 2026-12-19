# Glossary: verona-permissions

Shared terms, including [paths](../../GLOSSARY.md#paths),
[approval ids](../../GLOSSARY.md#operation-approval-and-command-ids) and the
meanings of [mode, decision, grant and ceiling](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Effect**: `Effect` (`crates/verona-permissions/src/rule.rs`), `allow`,
  `ask` or `deny`, ordered `Allow < Ask < Deny`. When matching rules
  disagree, the strictest wins, whatever their layers.
- **Rule**: `Rule`, an effect, a `ToolSelector` and `ArgPattern`s that must
  all match. A selector is a [qualified tool name](../../GLOSSARY.md#tool-names)
  or a glob over one, such as `mcp__github__*`. An allow rule must cover the
  whole call: every path it touches, and one simple command. A deny or ask
  rule needs one matching path or one matching command in a chain.
- **Rule layer**: `Layer` (`crates/verona-permissions/src/rule.rs`), where a
  rule came from, in citation order: `managed`, `flags`, `session`, `local`,
  `personal`, `project`, `user`, `builtin`. The layer only picks which
  matching rule a decision cites. `settings::rules`
  (`crates/verona-cli/src/settings.rs`) maps configuration layers onto it:
  `default` to `builtin`, and `env` and `flags` to `flags`.
- **Ceiling**: `Ceiling` (`disable_bypass`, `managed_allow_only`), managed
  policy's limits on the other layers. The CLI never sets it and never fills
  `Layer::Managed`; only tests do. #798 documents both as reserved for #138.
- **Mode and decision**: `PermissionMode`
  (`crates/verona-types/src/permission.rs`, with the deprecated alias `Mode`
  in `crates/verona-permissions/src/mode.rs`) is the baseline for a call no
  rule settles. `Matcher::decide` returns a
  `Decision`: an effect, its `Reason`, and the mode applied and requested.
  The order of steps is in the module docs of
  `crates/verona-permissions/src/matcher.rs`.
- **Tool info**: `ToolInfo`, the permission view of a tool: `read_only`,
  `edits_files`, `path_args`, `command_arg` and `opaque_shell`. `tool_info`
  (`crates/verona-core/src/scheduler.rs`) fills it by matching tool names;
  #766 has tools declare it.
- **Approval**: for an `ask`, the engine sends an `ApprovalRequest`
  (`crates/verona-permissions/src/approval.rs`) through an `ApprovalFlow` to
  the client's `Approver`. A person answers with an `ApprovalDecision`
  (`allow-once`, `allow-and-remember` or `deny`). The `ApprovalOutcome`
  adds who answered (`ApprovalSource`). With no approver, a timeout or an
  unavailable approver, the `Fallback` answers: `deny` unless configured,
  and never remembered.
- **Suggested and remembered rule**: `ApprovalRequest.suggested_rule` is
  the allow rule that covers exactly this call, or `None` when no rule
  can. Remembering it yields a `RememberedRule`. Its `RememberScope`
  (`session`, `project`, `shared-project`, `user`) selects the layer
  (`session`, `personal`, `project`, `user`). `ApprovalFiles`
  (`crates/verona-permissions/src/remember.rs`) writes non-session scopes to
  settings, and the engine journals every remembered rule as a session
  grant.
- **Untrusted observations**: `Authority::of`
  (`crates/verona-permissions/src/provenance.rs`) marks tool results,
  server tool results and documents untrusted by block shape, never by
  text. `Observations` says whether a request holds any. A rule with
  `when_untrusted` applies only then, and must ask or deny.
- **MCP description id**: `Rule.mcp_description_id` and `McpDescription.id`, a
  `McpDescriptionId` (`crates/verona-types/src/fingerprint.rs`) naming one MCP
  tool description and schema (computed in `crates/verona-mcp/src/catalog.rs`)
  and written as 64 lowercase hex digits. A remembered MCP allow covers only
  that id. A changed description always asks. Reading a rule rejects a
  malformed id; compiling it rejects an id on anything but an unconditional
  allow of one `mcp__` tool.
- **Path policy**: `PathPolicy` (`crates/verona-permissions/src/paths.rs`)
  checks the canonical path against the workspace, extra roots (`RootAccess`)
  and `ProtectedPath` patterns (`Protection`: `WriteOnly` or `ReadWrite`).
  Rule path patterns (`PathPattern`, `PathAnchor`) instead see lexically
  normalized paths and do no I/O. That normalization copies `verona-exec`'s;
  #757 keeps one.
- **Trust record**: `WorkspaceTrust`
  (`crates/verona-permissions/src/trust.rs`) stores the host's
  `TrustStatus` (unknown, declined or trusted) for one canonical checkout in
  `<state>/workspace-trust/<project key>.json`. See workspace trust in the
  [verona-config glossary](../verona-config/GLOSSARY.md).
- **Claude rule import**: `import_rules`
  (`crates/verona-permissions/src/claude.rs`) translates Claude Code
  permission strings and rejects a list with any unsupported entry.
  `builtin_name` maps tool names, such as `Bash` to `shell`. `Edit(path)`
  covers `edit`, `multi_edit`, `write` and `apply_patch`; `verona-commands`
  maps `Edit` differently, and #744 defines each group once for both.
