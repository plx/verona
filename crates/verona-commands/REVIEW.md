# Review notes: verona-commands

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-commands`.

- Claude import fails closed. A file that needs dynamic shell injection, an
  unrecognized `disallowedTools` entry, an unsupported runtime restriction
  or an unresolvable model is reported as a problem and does not load. An
  allowance it cannot map is only a warning (`src/claude.rs`,
  `src/claude/tools.rs`).
- An unrecognized field that could be a misspelled limit also rejects the
  file (`misspelled_limit`, `src/claude/tools.rs`). The limits are the
  fields that the importer refuses, and an agent's `tools` and
  `disallowedTools`. Any other unrecognized field is a warning that names
  it, because Claude Code adds fields. Does a new Claude Code field mention
  tools, or is it one typo away from a limit? Handle it in `agent` or
  `command` (`src/claude.rs`), or its files stop loading.
- Does the change refuse another agent field? Give it a label in
  `Field::limit` (`crates/verona-cli/src/run/profiles.rs`), or the log shows
  its misspelling as `Other`.
- `Cause::without_values` (`src/discover.rs`) never quotes a field's value,
  because `verona doctor` prints its text. Does a new error hold text from
  the file? Only a field's name may go in.
- Claude tool groups come from `verona_permissions::claude`. Disallowing
  `Edit` on an agent removes `edit`, `multi_edit` and `apply_patch`.
  `Write` is separate. An `Edit` permission in a command's `allowed-tools`
  also requests `write` (`src/claude/tools.rs`).
- A deny-list without an allow-list keeps every other tool of the host and of
  the engine (`Sources::tools`, `Sources::engine_tools`). A host passes
  `verona_core::api::Engine::TOOLS` for the second. A denial can use a Verona
  name only for an engine tool. A denied `edit` is refused, because it would
  leave `multi_edit` and `apply_patch`. `Skill(name)` is refused too, because
  a list of tools can't name one skill.
- `Agent::denied_tools` keeps what a deny-list names. The engine adds the
  tools for loading a deferred tool to a child's list, but never one that is
  denied (`limit`, `crates/verona-core/src/api/engine/children.rs`).
- Requested tools stay requests. `tool_grants` reach a scope only when the
  user grants them, and only for a command with a result contract
  (`CommandGrant`, `crates/verona-core/src/commands.rs`). An agent's
  `tools` only narrows what the host offers: omitted means the host's
  tools, `[]` means none.
- `TemplateRef`'s digest covers the whole file, front matter included, so
  a change to grants or the result contract changes the recorded
  reference. Native bodies render in `verona-prompt`'s strict environment,
  where a missing argument is an error; Claude bodies use single-pass
  substitution.
- An MCP prompt registers as `mcp__{server}__{prompt}`, and its messages are
  server content. Server names construct a `ToolNamespace`. The prompt
  follows `valid_prompt_name` in `src/registry.rs`.
- Precedence is fixed. A built-in command beats a file and the first file
  wins; the others stay in `shadowed`. Within a scope a native agent
  profile beats a Claude one, and project beats personal. Project agent
  directories come closest to the working directory first, and below one
  directory the file that is fewer levels down. A rejected file
  stays in the report's problems with its path, never dropped.
- Every file that discovery reads is a regular file whose canonical path
  `PathBoundary` (`crates/verona-config/src/boundary.rs`) found inside the
  project or the user's directory. A missing directory is no problem; a
  dangling link to a file is one.
- Every search goes through `Search` (`src/discover.rs`), which gives each
  file once and keeps `MAX_LEVELS` and `MAX_ENTRIES`. It never enters a
  linked directory. Does a host need a filter of its own for repeated files?
  Fix the search instead.
