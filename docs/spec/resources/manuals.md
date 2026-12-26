# Static manuals and Agent Skills import

**Design proposal** · [Design index](README.md) · [Tracking issue #1572](https://github.com/plx/verona/issues/1572)

A manual supplies reference material. **It has no parameters, accepts no arguments, never expands templates and never initiates work.** Selecting a manual or one of its declared sections chooses existing bytes. It cannot interpolate a path, substitute an alias, evaluate front matter or execute a bundled script. A command can request that a manual be loaded alongside its own prompt.

## Native form

A standalone `MANUAL.md` can supply a short name, a one-line description of when to consult it and a literal UTF-8 Markdown body. A package can instead name multiple manuals and nominate one default. An optional static section index gives each topic a stable key, a short description and a source file within the package. Reject duplicate or missing sections, invalid text, blank bodies and unsupported behavioral fields. Do not derive identifiers from mutable heading text. The following draft file belongs to `@builtin//read:manual`.

```markdown
---
name: read
description: Choose between line ranges and matching windows.
sections:
  - key: selection
    description: How overlapping windows merge.
    source: sections/selection.md
---
Use read for a contiguous range. Consult selection for matching windows.
The text {{ path }} in an example is literal.
```

A whole load includes the main body and declared sections in index order. A section load includes only that section. Assemble them as distinct static fragments with host-owned provenance. Loading the last missing fragment completes the set. A tool can reference a different manual directly, such as `:advanced`. Links to other resources are references, never automatic transclusions. Keep a section key separate from the package label.

## Import boundary

Adapt the [existing skill loader](../../../crates/verona-skills/README.md). Preserve its supported roots and compatibility switches, case fallback, discovery precedence, validation corpus, shadow reports, budgeted descriptions and frozen source. Map the winning `SKILL.md` to a static manual with original origin and revision. Represent its body as one fragment unless explicit static sections are supplied through a separate native resource. A provider-specific command format belongs in the [command importer](commands.md). Never infer a task, model permission or template from skill prose. Report unsupported behavior-bearing fields instead of silently widening authority.

References, assets and scripts remain separately accessible through the existing guarded bundle path, including `skill://` where supported. Reading a reference is a new authorized read. Running a script is a separate authorized operation. Preserve the existing distinction between captured manual bytes and a live bundled file. A changed live file cannot serve as historical evidence for a previous read. An imported `allowed-tools` declaration remains a request. Only the existing explicit host policy can grant its approved intersection, scoped and recorded separately. Plain manual loads create no grant.

Use [#1392](https://github.com/plx/verona/issues/1392) for the project discovery rule and [#1403](https://github.com/plx/verona/issues/1403) for child skill listing and `scope_enter` eligibility. Feed that same eligibility to the native index. Do not leak undiscoverable names in suggestions or error messages. Distinguish budget omissions from policy exclusions.

## Visibility on the selected path

Extend [capability entries](../../../crates/verona-model/src/capability.rs) and [materialization](../../../crates/verona-core/src/capabilities.rs). Use an immutable manual reference plus its resolved label, revision and fragment key. The root body has its own key. Two aliases for the same binding share coverage.

1. At request preparation, derive visible fragments from the selected path, active capability entries and what the adapter can actually include. An index line, historical event, summary, artifact pointer or retained grant supplies no coverage.
2. Resolve and check the requested binding. Add only missing fragments to the current region, in author order. An inherited complete copy needs no duplicate body. A repeated load can report that it is already visible. Keep existing scoped-skill refusal semantics at the compatibility boundary. Never quietly truncate a fragment and mark it present.
3. A fold removes local coverage. A rewind follows the selected path. After compaction or an epoch rebuild, count only fragments materialized again. Respect retained command requirements. A sibling can independently reload a missing section. A new revision cannot reuse old coverage. A failed load publishes no partial activation.
4. Keep knowledge separate from callability. Loading a manual never activates a mode. A model that already knows a mode still needs an exposed interface and normal authorization, with no compulsory manual read.

Test section then whole, whole then section, inherited content, folding, rewind, restart, two revisions, a restricted child, and an imported skill with literal `{{ broken` and an inert script. Compare the actual frozen requests as well as the active path. The existing [scoped skill experiment](../../../crates/verona-skills/README.md#scoped-activation-experiment) is the baseline.

## Deferred question

Would selecting among separately authored **static** variants for agents or models improve outcomes enough to justify extra review and maintenance? Study fallback, source identity, selection at a model change, disclosure costs, deduplication and replay only after the base experiment. No filename convention, runtime selector, parameter mechanism or template profile is part of v1.
