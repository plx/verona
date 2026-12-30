# Typed commands and scope entry

**Design proposal** · [Design index](README.md) · [Tracking issue #1574](https://github.com/plx/verona/issues/1574)

A command initiates agent work. It owns the input contract, prompt, invocation policy and intended placement of that work. It can request capabilities, a role, grants and a structured outcome. It can name [static manuals](manuals.md) but cannot pass arguments to them.

Build on [slash command definitions](../../../crates/verona-commands/README.md), [command preparation and entry](../../../crates/verona-core/src/commands.rs) and [data model §11.4](../data-model.md#114-commands-and-harness-initiated-scopes). The existing path can expand a plain prompt or enter a contracted scope. The first new scoped path also requires an outcome contract. Keep these choices visible in the definition.

## Example

A proposed `COMMAND.md` exported as `@workspace//review:command` and bound to `/review` has static front matter. The body is a command template. The optional goal field is also command text. Parse the configuration once and render only declared text fields.

```markdown
---
description: Review a source file for retry behavior.
parameters: ":inputs"
caller: user
placement: scope
goal: "Review retries in {{ params.path }}"
manuals: ["@builtin//read:advanced"]
result_contract: ":findings"
---
Inspect {{ params.path }} at {{ params.depth }} depth.
Cite the lines supporting each finding.
```

The `:inputs` export is a [native schema](schemas.md). A path is a structural string in v1. The operation that opens it must check access and handle missing files.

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

For `{"path":"src/retry.rs","depth":"quick"}` the goal becomes “Review retries in src/retry.rs”. The scope receives the expanded prompt and the unchanged manual. `:findings` might require `{"summary":"...","lines":[3,5]}` with an array of positive integers. That schema is static. It applies to the structured part of the scope outcome, independently of any tool output and session-wide final-answer contract.

## Admission and placement

The host supplies the authenticated caller and requested placement. Consult the frozen policy before exposing a command and again at invocation. Treat caller and placement as separate dimensions.

| Request | First experiment | Constraints |
| --- | --- | --- |
| User, current context | Explicit plain prompt expansion | No new attempt, scoped loads, contract or attempt grants |
| User, new scope | Contracted entry | Require the finish capability, resolved contract and permitted initial loads |
| Model, direct invocation | Deny by default | A future explicit opt-in must preserve model authority and ordinary proposal review |
| Model, child or side scope only | Reserved, reject in v1 | A future delegation policy must restrict the destination and inherited capabilities |
| Unsupported or unknown policy | Refuse | Never fall back to a more permissive placement |

A command that is user-only stays unavailable to a model even if the model knows its label. No new model dispatch tool is required to test negative cases. A user-selected child profile remains distinct from a command's authorization. No interactive form is required.

## From invocation to outcome

1. Resolve the command, aliases, dependencies and revision. Enforce policy and validate named JSON arguments before rendering or asking for grants. Reject unknown keys, malformed values and missing required input with a pointer and safe hint. Preserve the supplied values separately from any future resolved identities.
2. Render the prompt and optional goal or success-criteria text under the [command profile](templates.md). With no separate goal, use the prompt. Store the complete definition identity and actual rendered values as protected session evidence. An offline preview performs no model work, loads or grants. Identical inputs against the same revision yield identical text at entry.
3. Resolve requested role, manuals, optional tool activations and outcome schema before changing the active path. Reject unavailable required resources. A grant must be explicitly requested, independently authorized by the host, bounded by existing permissions and tied to this attempt. A model cannot manufacture user approval.
4. Use the existing entry transition for the declaration, goal, template reference, outcome contract, prompt, requested initial capabilities and authorized grants. Keep command provenance and the actual initiating actor distinguishable. A failed preparation creates no active scope or leaked grant. Do not fabricate an entering tool call for user-initiated work.
5. Check the structured outcome before allowing the normal finish decision. A mismatch keeps the attempt open for correction. Preserve the goal, active requirements and contract across compaction. End local activations and grants on closure. A retry cannot inherit expired authority. Fold the accepted outcome and explicitly retained references only. Replay uses stored inputs and rendered content, even if the command has changed.

## Compatibility and tests

Keep existing positional `args` and raw input for legacy commands, Claude's single-pass substitution and refusal of unsupported restrictions, and MCP prompts' server-provided roles. Do not reinterpret imported text a second time. Do not infer typed parameters from argument hints. Keep command aliases separate from protocol command IDs and skill names.

Test offline expansion against scoped entry, denied caller and placement, a literal template in an argument, a missing dependency, an unrequested grant, an invalid then corrected outcome, compaction, retry, fold and replay after editing only metadata. Preserve the [existing compaction fix](https://github.com/plx/verona/issues/1320).
