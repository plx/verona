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
  not empty, with no `/`, `\`, whitespace or control characters. A native
  file's stem is one, an imported Claude command joins its subdirectories
  with `:`, and an MCP prompt is `mcp__{server}__{prompt}`. A user may type
  one leading `/`, which `without_slash` strips. Agent names follow the same rule
  (`AgentName`, `crates/verona-commands/src/agent.rs`).
- **Native command**: `Command`, a Markdown file in `.verona/commands/` or
  `<config>/commands/` (`Origin`: `project` or `user`,
  `crates/verona-commands/src/discover.rs`), with `Metadata` as its
  [front matter](../../GLOSSARY.md#front-matter) and a MiniJinja goal body
  that sees `args`. It renders to a `RenderedCommand`,
  the values for entering a scope: goal, capabilities, tool grants, role
  and result contract.
- **Tool grants**: `Metadata.tool_grants`, the tools a command asks to use
  in its scope. The user can grant them only to a command with a result
  contract, and each one granted is journaled as an attempt-scoped grant
  (`CommandGrant`, `crates/verona-core/src/commands.rs`).
- **Template reference** pairs a `TemplateId` such as `commands/review.md`
  or `agents/review.md` with the `TemplateDigest` of the whole file, front
  matter included (`TemplateRef` in `crates/verona-prompt/src/template.rs`).
  Imports add the `claude/` prefix and use the file stem for agents and
  the colon-separated name for commands.
- **Agent definition**: `Agent` (`crates/verona-commands/src/agent.rs`), a
  child-agent profile selected by its `AgentName`: a prompt, a `role` (default `child`), an optional
  `AgentModel`, `inherit_overrides`, and `tools`, an exact allow list.
  An `AgentModel` is a `ModelPin` or the model of the parent, which only an
  imported file can ask for. `ModelPin.provider` is a `ProviderId`, a
  [registration key](../../GLOSSARY.md#provider).
- **Claude import**: `claude::command` and `claude::agent`
  (`crates/verona-commands/src/claude.rs`) read Claude Code files into the
  same types and return them as `Imported` with `warnings`.
  `crates/verona-commands/src/claude/tools.rs` maps `Agent` and `Task` to
  `child_spawn`, `child_send` and `child_wait`. It calls
  `verona_permissions::claude::builtin_tools` for agent lists and
  `rule_tools` for command permissions. See the
  [tool groups](README.md#claude-code-compatibility).
- **MCP prompt**: a prompt a connected server advertises (`Prompt`,
  `crates/verona-commands/src/registry/mcp.rs`). Its `Role` is the prompt
  message author, not a model role.
