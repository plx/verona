# Scoped resources in Verona

**Design proposal · 26 December 2026** · [Tracking issue #1568](https://github.com/plx/verona/issues/1568)

A model may need a reader's advanced interface for just one part of a task. It should be able to learn that interface, use it and pass a finding back to its parent without carrying all the instructions and intermediate output forward. The evidence must remain identifiable even when the package changes.

This proposal extends the [accepted session data model](../data-model.md), especially §§3, 4, 6–9, 11–13 and 16. The [headless review](../../testing/scoped-resources.md) exercises stages 1–5 with a scripted provider. Use the [documentation index](../../README.md) for the current APIs and limits. The contracts and invariants below are the design reference. Manifest spellings, example file layouts, limits and the proposed division of new modules are starting points for review. Record a change to the data model there before implementing any incompatible behavior.

## Design and delivery order

| Stage | Design | What it contributes | Tracking |
| --- | --- | --- | --- |
| 1 | [Resource labels, packages and revisions](packages.md) | Named roots, bounded discovery, typed exports, explicit aliases and frozen bindings | [#1569](https://github.com/plx/verona/issues/1569) |
| 2a | [Native JSON Schema profile](schemas.md) | Structural validation, local references, diagnostics and provider projections | [#1570](https://github.com/plx/verona/issues/1570) |
| 2b | [MiniJinja profiles](templates.md) | Strict, bounded command and view rendering with validated contexts | [#1571](https://github.com/plx/verona/issues/1571) |
| 3 | [Static manuals and Agent Skills](manuals.md) | Literal reference sections whose visibility follows the selected path | [#1572](https://github.com/plx/verona/issues/1572) |
| 4 | [Tool modes](tools.md), [supervised execution](execution.md) and [result views](views.md) | Deferred signatures, checked evidence and independent presentation | [#1573](https://github.com/plx/verona/issues/1573) |
| 5 | [Typed commands](commands.md) | Invocation policy, goals, initial capabilities and structured scope outcomes | [#1574](https://github.com/plx/verona/issues/1574) |
| 6 | [Contextual types](semantic-types.md) | Later study of resolution, validation, normalization and diagnostics | [#1575](https://github.com/plx/verona/issues/1575) |
| 7 | [Interactive input](interactive-input.md) | Later study of argument editing, completion and resource selection | [#1576](https://github.com/plx/verona/issues/1576) |

Stages 1–5 form the **first headless experiment**. This is post-MVP relative to [the original harness roadmap](https://github.com/plx/verona/issues/3). The sequence expresses dependencies. The schema and template work can share fixtures. Manuals need resource identities and visibility, never a renderer. Command preparation and supervised execution can proceed in parallel. The task links on GitHub identify the exact prerequisites for each change.

## Boundaries that must hold

| Concept | Host decision | What it cannot do by itself |
| --- | --- | --- |
| Package | Which named resources and bytes constitute a revision? | Grant trust, install a hook or replace a built-in |
| Manual | Which static fragments are visible here? | Accept parameters, expand templates, initiate work or expose a callable |
| Mode | Which operation and pair of schemas does this name select? | Authorize access or silently alter the next call |
| View | How should a captured result be displayed? | Change execution status, retry an operation or supply control instructions |
| Command | Who can start what work, where and with which outcome contract? | Confer permissions by declaring them |
| Hook | What does an event binding do at this lifecycle point? | Inherit authority from a matching schema |

Discoverability, material visible to a particular model request and permission to act are distinct. A fold changes visibility. It cannot erase an external effect. Replay reconstructs recorded facts and exact submitted content. New inspection of stored evidence is a separate, authorized action.

## Where this fits

| Existing owner | Change at that boundary |
| --- | --- |
| [Configuration](../../../crates/verona-config/src/boundary.rs), [skills](../../../crates/verona-skills/README.md) and [commands](../../../crates/verona-commands/README.md) | Share label and inventory resolution below their adapters. Preserve the adapters' established precedence, validation and refusal rules. |
| [Tools](../../../crates/verona-tools/README.md) and [prompts](../../../crates/verona-prompt/src/template.rs) | Extend the existing schema checks, tool registry, result and strict renderer. Let the host pass data across these boundaries to avoid a reverse dependency. |
| [Context](../../../crates/verona-context/src/tool_search.rs) and [core](../../../crates/verona-core/src/capabilities.rs) | Project eligible modes and visible fragments using the existing scheduler, capability entries and request snapshots. |
| [Model](../../../crates/verona-model/src/capability.rs) and [store](../../../crates/verona-store/src/objects.rs) | Keep the reducer pure. Store immutable objects before publishing references and keep historical records readable. |
| [Execution](../../../crates/verona-exec/AGENTS.md) and [processes](../../../crates/verona-process/AGENTS.md) | Apply host policy and use the existing process-tree owner. Keep external tool launch separate from discovery. |

Reuse [#765](https://github.com/plx/verona/issues/765)–[#767](https://github.com/plx/verona/issues/767) for tool identity and capabilities, [#1392](https://github.com/plx/verona/issues/1392) for project path policy and [#1403](https://github.com/plx/verona/issues/1403) for child skill visibility. Keep legacy inputs as explicit adapters. Require tests for older serialized bytes and for intentional differences between consumers. No blanket registry replacement or new package manager is required.

## Headless experiment

Use a scripted provider and local fixtures. Capture both the selected path and the actual provider requests. Keep the source, operation and checked results fixed when comparing presentations.

1. Run an ordinary read with the compact default. Verify that neither the advanced schema nor manual body is present. Compare against an eager listing.
2. Enter a typed review command. Load one manual section, activate `read.matches` and use it on overlapping windows. Show the same captured value as plain text and mock XML. Independently vary eager versus deferred exposure and full versus on-demand guidance.
3. Finish with a checked outcome and a retained evidence reference. Confirm local loads leave the parent request. Revisit the section in another scope and render the retained result after editing the source. Verify zero additional tool executions for inspection.
4. Change the package between advertisement and reply. Revoke permission, interrupt a small external transform and break a view after a recorded effect in separate cases. Check the old binding or explicit refusal, one terminal disposition and no implicit retries.

Record success, discovery misses, invalid calls, repairs, requests, context bytes or estimated tokens, omissions, cold and warm latency and correctness after folding. Compare view readability separately from schema cost. Scripted fixtures establish behavior and cost, not a claim about model preference. Use measured failures to decide whether to add another mode or backend.

## Deliberate deferrals

Stages 6 and 7 and the [static variant question](manuals.md#deferred-question) are research only. No agent-specific filename convention is chosen. Further candidates include multi-range reading, shared macros, resident workers, a diagnostic tool explicitly bound as a hook, and measured optimization of process startup. A hook study must address timing, ordering, vetoes, failure, recursion and authority separately. Leave distribution and plugins to [#134](https://github.com/plx/verona/issues/134) and [#135](https://github.com/plx/verona/issues/135), frontend choice to [#144](https://github.com/plx/verona/issues/144), and background work and retention to their session-model owners.
