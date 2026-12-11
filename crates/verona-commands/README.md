# Slash command definitions

Put a Markdown file in the project's `.verona/commands/` directory or the Verona user configuration's `commands/` directory. Its filename supplies the slash command name. For example, `review.md` defines `/review`.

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

## Named child agent profiles

Put a profile in `.verona/agents/<name>.md` or your Verona user config's `agents/<name>.md`. The body is the child's prompt. For example, `reviewer.md` can contain:

```markdown
---
description: Review a change for correctness.
role: reviewer
tools: [read, grep]
---
Inspect the changed code and explain any findings with file locations.
```

A profile defaults to the `child` role. Set `model: {provider: acme, model: fast}` to pin its role to a model on a registered provider. Parent role pins otherwise carry over. Set `inherit_overrides: false` to resolve from ordinary provider preferences. `Agent::resolve` provides the resulting choice and selection trace without sending a model request.

Tool names are exact. Omitting `tools` permits tools the host offers, while `tools: []` selects an empty tool set. The allow-list can narrow the tools the host already permits. `discover::discover_agents` lists each valid profile, its path and origin, and reports individual rejected files.
