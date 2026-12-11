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
