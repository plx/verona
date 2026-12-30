# Agent notes: verona-commands

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns slash command and agent definitions, their discovery, the
  `Registry`, MCP prompt registration and the Claude Code import of both.
- Rendering is `verona-prompt`'s (`TemplateRef`, its strict environment);
  granting `tool_grants` is `verona-core`'s (`CommandGrant`).
- In `crates/verona-commands/src/claude/tools.rs` use
  `verona_permissions::claude::builtin_tools` for agent tool lists and
  `rule_tools` for `allowed-tools`.
- Use `verona_types::ToolNamespace` for MCP server names. Keep prompt
  names under the command rules in `crates/verona-commands/src/registry.rs`.
- Front matter splitting is `verona_types::FrontMatter::split`'s, shared
  with `verona-skills`. Look for no `---` line or byte-order mark here.

## Rules

- Claude import fails closed: an entry it cannot honor is a problem and the
  file does not load. Only an unmappable allowance and a field that Claude
  Code may have added are warnings. Reject an unrecognized field that could
  be a misspelled limit (`misspelled_limit`). Put each field that the
  importer refuses or applies as a limit in the list for `unsupported`.
- Parse a named-parameter command only with `command::typed::TypedCommand`
  in `crates/verona-commands/src/command/typed.rs`. The host supplies the
  caller and requested placement separately. A hint never enables this path.
- Requested tools stay requests; an agent's `tools` only narrows what the
  host offers (omitted is all, `[]` is none).
- Precedence is fixed: a built-in beats a file, the first file wins, and
  the rest stay in `shadowed`. A rejected file stays in the report.
- Check each discovered file with `verona_config::boundary::PathBoundary`.
  Give the original and resolved paths to the host's `DiscoveryGate` before
  opening the resolved path, including for Claude Code and agent files.

## Types

- Build a definition's `TemplateRef` with `command::definition_ref`.
  It checks the `TemplateId` and hashes the whole file with `TemplateDigest`.
- Command names are `CommandName` and agent names
  `AgentName` (`src/command.rs`, `src/agent.rs`). Strip a typed slash only
  with `without_slash`, or parse with `CommandName::from_typed`.
  `ModelPin.provider` is a registration key, never an adapter id.

## Tests

- `crates/verona-commands/tests/` (agents, Claude import, commands,
  registry); unit tests sit in `src/`.
- `bazel test //crates/verona-commands/...`
- `bazel build --config=lint //crates/verona-commands/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).
