# Slash command definitions

Put a Markdown file in the project's `.verona/commands/` directory or the Verona user configuration's `commands/` directory. Its filename supplies the slash command name. For example, `review.md` defines `/review`. A command name is not empty and has no `/`, `\`, whitespace or control characters (`CommandName`), and a user may type it with or without one leading slash.

```markdown
---
description: Review changes on a branch.
argument_hint: BRANCH
capabilities: [review-guide]
tool_grants: [read, grep]
role: reviewer
result_contract:
  type: object
  required: [summary]
  properties:
    summary: {type: string}
---
Review the changes on {{ args[0] }}. Return a summary of the findings.
```

The required `description` identifies the command. Its Markdown body is the scope goal, rendered with Verona's strict MiniJinja environment. `args` contains the caller's positional arguments in order. A missing argument referenced by the body produces a render error.

The remaining fields are optional. `capabilities` specifies capability names to load, `tool_grants` names permissions the scope requests from its host, and `role` selects a model role. `result_contract` accepts a locally resolvable JSON Schema. The rendered scope carries a reference to the complete definition. Changing a grant or contract changes the reference even when the goal text stays the same.

`discover::discover` returns definitions and diagnostics with their paths. When a project and user define the same command, both entries retain their origin. `Command::parse` and `Command::render` also work with source supplied directly by an embedding client.

Pass the host's [discovery gate](../../docs/configuration.md#which-skills-commands-and-agent-profiles-load) to each search for commands and agent profiles. A file that fails the check never reaches the parser and leaves the name available to later files.

## Named child agent profiles

Put a profile in `.verona/agents/<name>.md` or your Verona user config's `agents/<name>.md`. The CLI reads the project's profiles from the working directory [up to the repository root](../../docs/user-guide.md#delegate-to-a-child-session). The name follows the command name rule (`AgentName`). The body is the child's prompt. For example, `reviewer.md` can contain:

```markdown
---
description: Review a change for correctness.
role: reviewer
tools: [read, grep]
---
Inspect the changed code and explain any findings with file locations.
```

A profile defaults to the `child` role. Set `model: {provider: acme, model: fast}` to pin its role to a model on a registered provider. Parent role pins otherwise carry over. Set `inherit_overrides: false` to resolve from ordinary provider preferences. `Agent::resolve` takes the parent's settings and model, and provides the resulting choice and selection trace without sending a model request.

Tool names are exact. Omitting `tools` permits tools the host offers, while `tools: []` selects an empty tool set. The allow-list can narrow the tools the host already permits. The prompt of the child describes only the tools on the list. On a [small local model](../../docs/roles.md#local-server-profiles), the child in the example starts with `read` and loads `grep` when it needs it. Verona adds `tool_search` and `call_tool` for that, so you don't have to list them. `discover::discover_agents` searches the project directories that the host passes, in that order, and lists each valid profile, its path and origin, and reports individual rejected files. An error's message can quote the file. `Cause::without_values` gives the reason without the value of any field.

## Preview a package command

A host can opt into named parameters for a public command resource. Use
`verona commands preview` or the [terminal draft editor](../../docs/tui.md#preview-a-package-command).
For a complete example, put these four files together in
`.verona/packages/review/`.

Declare the public command and two private contracts in `package.yaml`.

```yaml
version: 1
resources:
  command: {kind: command, source: COMMAND.md, public: true}
  inputs: {kind: schema, source: inputs.json}
  findings: {kind: schema, source: findings.json}
```

The static header of `COMMAND.md` declares the accepted caller and placement.
Only the body and optional goal use the command template profile.

```markdown
---
description: Review a source file for retry behavior.
parameters: ":inputs"
caller: user
placement: scope
goal: "Review retries in {{ params.path }}"
result_contract: ":findings"
---
Inspect {{ params.path }} at {{ params.depth }} depth.
Cite the lines supporting each finding.
```

Require both named inputs in `inputs.json`. A string naming a path grants
no right to open the file.

```json
{
  "type": "object",
  "properties": {
    "path": {"type": "string", "minLength": 1},
    "depth": {"type": "string", "enum": ["quick", "thorough"]}
  },
  "required": ["path", "depth"],
  "additionalProperties": false
}
```

Define the expected structured outcome in `findings.json`.

```json
{
  "type": "object",
  "properties": {
    "summary": {"type": "string"},
    "lines": {"type": "array", "items": {"type": "integer", "minimum": 1}}
  },
  "required": ["summary", "lines"],
  "additionalProperties": false
}
```

Run the offline check at the project root.

```sh
verona commands preview @workspace//review:command --packages .verona/packages \
  --placement scope --params '{"path":"src/retry.rs","depth":"quick"}' --json
```

The goal becomes “Review retries in src/retry.rs”. A command with no
separate goal uses the prompt as its goal. The file body and explicit
goal each use the [command template profile](../../docs/configuration.md#native-command-and-view-templates).
Write both inline. This command format declares no includes.
The template id is `commands/workspace/review/command.md` in this example.
The digest covers the complete file, including the header.

A scope requires a `result_contract`. It can request a `role`, `tool_grants`
and `manuals`. Each requested tool is a logical name such as `read`.
A command can request up to 512 manuals or sections in total, including
repeated requests. Each selection is a label or a record such as
`{manual: ":advanced", section: selection}`. A cross-package reference
must also be a declared dependency. Preview and entry allow up to 32 MiB
of manual bodies together. Each distinct label counts once, including
all its sections, even if several labels share a file. Preview displays
requests without loading manuals or granting tools. For a plain expansion use
`placement: prompt` and omit all of these fields, including `goal`.

A host resolves aliases in its frozen package bindings, then calls
`verona_core::prepare::commands::BoundCommand::bind` on the absolute
label. Supply the authenticated caller, requested placement and JSON
record to `preview`. The first version accepts only a direct user and
rejects unknown placements. The returned immutable preview retains the
original input separately from the rendered prompt and goal. Its revision
covers the complete file, declared dependencies and rendering contracts.

## List and invoke commands

The command registry is available from `verona commands list`. Use `--json` to list source paths, descriptions, argument hints and shadowed definitions. Run `verona commands invoke /help` for the built-in listing or `verona commands invoke /review main` to print a local command’s expansion. With `--json`, invocation also returns the template identity, requested grants, loads and result contract. These operations work offline.

Applications can add a connected MCP server’s advertised prompts with `Registry::register_mcp`. Its prompts appear as `/mcp__SERVER__PROMPT`. Invocation passes named arguments to the supplied `PromptClient` and returns the server's messages in order, preserving their roles and content blocks. Refreshing one server replaces only its previous entries. The standalone CLI currently discovers local files. [MCP prompt listing and invocation](https://ts.sdk.modelcontextprotocol.io/v2/clients/calling#get-a-prompt)

With a connected `Arc<verona_mcp::McpSource>` named `source`, call `registry.register_mcp("notes", source.list_prompts().await?, source.clone())?` to load or refresh its prompts. The same connection handles invocation. Discovery reads up to 64 pages with a 256 KiB budget across all prompt arrays and cursors. Each invocation allows 256 KiB of messages. Treat these user-selected messages as server-provided content. Verona reports a request for extra input as an error and leaves the prompt unfulfilled.

## Claude Code compatibility

Use `claude::discover_commands` and `claude::discover_agents` to import project definitions under `.claude/commands` and `.claude/agents`. For subagents, pass the project directories to search, with the closest to the working directory first. Pass the personal Claude configuration directory to include its definitions. Reports retain each file's path, origin and compatibility diagnostics. For example, `.claude/commands/maintenance/describe.md` defines `/maintenance:describe`. The filename selects a command and the YAML `name` selects a subagent, whose subdirectory does not matter. [Claude command file layouts](https://code.claude.com/docs/en/skills#how-a-skill-gets-its-command-name)

Both functions read subdirectories, and the files closest to the searched directory come first. A search goes `discover::MAX_LEVELS` levels down and looks at `discover::MAX_ENTRIES` files and directories at most. It does not enter a linked directory. The report's problems name each deeper directory, the one where the search stops at the limit of files and, for subagents, each linked directory. A report has each file once, even if the project is the home directory. For subagents that also holds if several links lead to one file. For commands, each link defines a command of its own.

Claude command bodies use Markdown and single-pass argument substitution. `$0`, `$ARGUMENTS[0]` and the first name in the optional `arguments` list receive the first positional argument. `$ARGUMENTS` receives the whole input. Use `Command::render_with_input` when the original quoting or spacing is available. Ordinary `Command::render` joins its arguments with spaces. The importer maps `argument-hint` and unqualified `allowed-tools` to Verona metadata. `allowed-tools` holds permission rules, so `Edit` there requests `write` as well as `edit`, `multi_edit` and `apply_patch`. It reports skipped qualified allowances. Command files requiring dynamic shell injection or unsupported restrictions appear in the report's problems. [Claude argument substitution](https://code.claude.com/docs/en/skills#pass-arguments-to-skills)

The headless client offers imported subagents to `child_spawn` when `instructions.sources.claude` is enabled. Within each configuration scope, native profiles take precedence, and then the profile closest to the working directory. Below one `agents/` directory, the profile with the fewest subdirectories in its path wins. Project profiles take precedence over personal profiles. Common file and shell tools map to their Verona names. `disallowedTools` subtracts from the declared allow-list or, without one, from every tool that a child can have. That includes the tools that Verona adds itself: `child_spawn`, `child_send`, `child_wait`, `archive_search`, `archive_load`, `read_spill`, `load_skill`, `tool_search` and `call_tool`. You can deny these by their Verona names. If you deny `tool_search` or `call_tool`, the child can't load tools, so Verona [holds none back](../../docs/roles.md#local-server-profiles) from it. A host that adds a tool to `Agent::metadata.tools` must first check `Agent::denied_tools`. In `tools` and `disallowedTools`, `Edit` stands for `edit`, `multi_edit` and `apply_patch`, so a disallowed `Edit` removes all three. It keeps `write`, a separate tool you can list as `Write`. `Read` stands for `read` and `view_image`, so a disallowed `Read` removes both. `Skill` stands for `load_skill`, and `ToolSearch` for `tool_search`. An entry for only some uses of these two, such as `Skill(deploy)`, is skipped with a warning in `tools`. In `disallowedTools` it prevents loading the profile, while Claude Code removes the whole tool. In the `allowed-tools` of a command, both names are reported as unknown. An unrecognized denial prevents loading the profile. Profiles default to Verona's `child` role, and the field `model` [pins that role to a model](#models-of-imported-subagents). The headless importer reports unsupported runtime settings such as worktree isolation and permission modes. [Claude subagent configuration](https://code.claude.com/docs/en/sub-agents)

Claude Code ignores a field it does not recognize, so a misspelled limit limits nothing. Verona rejects a file with an unrecognized field that could be one of these:

- In a subagent: `tools`, `disallowedTools`, `permissionMode`, `isolation`, `hooks`, `maxTurns`, `mcpServers` or `skills`. Verona applies the first two. It also rejects a file that sets one of the others, because it cannot apply them.
- In a command: `disallowed-tools`, `context`, `agent`, `hooks`, `user-invocable` or `paths`. Verona rejects a file that sets any of them.

Ignoring case and punctuation, a field could be a limit if it is one typo away, such as `tolls`, `maxTurn` or `disalowed-tools`. A field whose name contains `tool` could be `tools`, or the deny list if it starts with `d`. So `tool` and `allowed-tools` reject a subagent, and `denied-tools` rejects either kind of file. In a command, `tools` and a misspelled `allowed-tools` only produce a warning. Without them, the command requests fewer tools.

Verona rejects the file even if it also has a correct limit. To use the file, remove the field. If you meant a subagent's `tools` or `disallowedTools`, you can correct it instead. The correct spelling of any other limit is rejected too. An unrecognized field that could not be a limit, such as `color`, only produces a warning, because Claude Code adds new fields.

### Models of imported subagents

`claude::agent` reads the field `model` in this order. Only the first match counts:

1. A name in `Sources::models`, which the host fills. It pins the role to the provider and model that the host gives.
2. `inherit`. It becomes `AgentModel::Parent`. The engine pins the role to the model that asked for the child, so the host does not need to supply it. A profile without the field has no pin, and the role's preferences choose.
3. A full Claude model ID, which starts with `claude-`. It pins the role to Anthropic.

Any other name rejects the file. A pinned model that cannot run, for example because of a missing key or the data policy, is an error in the child. No other model takes over.

The CLI fills `Sources::models` from the model catalog in use. The name of each Claude family, such as `sonnet`, `opus`, `haiku` or `fable`, means its newest model that is not deprecated (`Catalog::newest_claude_models`). An `aliases` entry of an Anthropic model wins over that. A user of the CLI can add one [in `models.json`](../../docs/configuration.md#your-changes-to-the-model-catalog). The user guide says [how the names differ from Claude Code](../../docs/user-guide.md#the-model-of-a-claude-code-agent).
