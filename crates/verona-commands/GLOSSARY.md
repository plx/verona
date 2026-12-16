# Glossary: verona-commands

Shared terms, including the meanings of
[command, grant and role](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Slash command**: a name a user invokes, without the leading slash,
  listed as a `CommandInfo` in a `Registry`
  (`crates/verona-commands/src/registry.rs`). Its `Source` is `builtin`
  (only `help`), a `file`, or an `mcp` prompt registered as
  `mcp__{server}__{prompt}`. A built-in beats a file and the first file
  wins; the others stay in `shadowed`. Invoking one returns an
  `Invocation`.
- **Command name**: `CommandName` (`crates/verona-commands/src/command.rs`):
  not empty, with no `/`, `\` or whitespace. A native file's stem is one, an
  imported Claude command joins its subdirectories with `:`, and an MCP
  prompt is `mcp__{server}__{prompt}`. A user may type one leading `/`,
  which `without_slash` strips. Agent names follow the same rule
  (`AgentName`, `crates/verona-commands/src/agent.rs`).
- **Native command**: `Command`, a Markdown file in `.verona/commands/` or
  `<config>/commands/` (`Origin`: `project` or `user`,
  `crates/verona-commands/src/discover.rs`), with YAML `Metadata` and a
  MiniJinja goal body that sees `args`. It renders to a `RenderedCommand`,
  the values for entering a scope: goal, capabilities, tool grants, role
  and result contract.
- **Tool grants**: `Metadata.tool_grants`, the tools a command asks to use
  in its scope. The user can grant them only to a command with a result
  contract, and each one granted is journaled as an attempt-scoped grant
  (`CommandGrant`, `crates/verona-core/src/commands.rs`).
- **Template reference**: `TemplateRef`
  (`crates/verona-prompt/src/template.rs`), the id `commands/<name>.md` or
  `agents/<name>.md` plus the `TemplateDigest` of the whole file, front
  matter included.
- **Agent definition**: `Agent` (`crates/verona-commands/src/agent.rs`), a
  child-agent profile selected by its `AgentName`: a prompt, a `role` (default `child`), an optional
  `ModelPin`, `inherit_overrides`, and `tools`, an exact allow list.
  `ModelPin.provider` is the `verona-roles` `ProviderId`, though its doc calls
  it the registered adapter name (#759 fixes the doc); see
  [provider](../../GLOSSARY.md#provider).
- **Claude import**: `claude::command` and `claude::agent`
  (`crates/verona-commands/src/claude.rs`) read Claude Code files into the
  same types and return them as `Imported` with `warnings`. Tool lists go
  through `verona_permissions::claude::builtin_name`: `Agent` and `Task`
  become `child_spawn`, `child_send` and `child_wait`, a denied `Edit` adds
  `multi_edit`, and a denied `Read` adds `view_image`
  (`crates/verona-commands/src/claude/tools.rs`). The permission importer maps
  `Edit` differently; #744 defines each group once for both.
- **MCP prompt**: a prompt a connected server advertises (`Prompt`,
  `crates/verona-commands/src/registry/mcp.rs`). Its `Role` is the prompt
  message author, not a model role.
