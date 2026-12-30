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

Would selecting among separately authored **static** variants for agents or models improve outcomes enough to justify extra review and maintenance? No filename convention, runtime selector, parameter mechanism or template profile is part of v1.

### Decision after the headless review [#1587](https://github.com/plx/verona/issues/1587)

Keep one common section. Shortening it explained almost all the byte
savings in this trial. There is no demonstrated improvement in repair or
task completion that would pay for maintaining a second selection rule.

To repeat the comparison in a disposable checkout, change only the literal
[windows section](../../../crates/verona-tools-fs/resources/read/windows.md)
in the [review experiment](../../testing/scoped-resources.md). Keep the
index, schema, input, turns and outcome checks fixed. Run the four
disclosure cases once for the original and once for each replacement.

```sh
bazel test //crates/verona-core:engine_api_test --test_output=all \
    --test_arg=resources::compare_the_same_review_across_four_disclosure_choices \
    --test_arg=--exact --test_arg=--nocapture
```

The table uses the row with `deferred: true, section: true`. Each of
the four texts produced a 10,514-byte first request, two manual loads
and two searches. Each run repaired the two deliberate errors and
returned lines 3, 5 and 10. The scripted caller already knew how to
make the call. These checks measure cost and compatibility. They cannot
establish that a reader understood the text.

| Static section | Source bytes | Total request bytes | What a reader loses |
| --- | ---: | ---: | --- |
| [Original](../../../crates/verona-tools-fs/resources/read/windows.md) | 488 | 201,221 | Nothing in this comparison |
| Short common text | 205 | 198,789 | Worked call and explicit line counts on each side |
| Reviewer text | 207 | 198,805 | Worked call and reminder to read again before editing |
| Editor text | 192 | 198,685 | Worked call, context defaults and counting guidance |

The trial texts below each used one line of UTF-8 and a final newline.

- **Common** — Match case-sensitive literals. Context defaults to zero. Overlapping windows merge. Count a hit line once. Check scan and omission flags before claiming absence. Read the current file before replacing it.
- **Reviewer** — Pass one or more case-sensitive literals. Counts before and after default to zero. Overlapping windows merge. Report each hit line once. Check for a stopped scan and omitted windows before claiming absence.
- **Editor** — Pass a path and case-sensitive literals. Overlapping windows merge. Check for an incomplete scan and omitted windows. Before replacing a file, use an ordinary read to verify the live version.

The editor version saved 104 bytes across fourteen requests compared
with the short common text. The reviewer version cost 16 more. Loading
the whole manual on entry gave the same differences with the deferred
reader. In both inline cases the editor version saved 78 bytes and the
reviewer version cost 12 more.

A change to the incomplete-scan warning needs review in both versions. A
reviewer that later edits the file would also miss the reminder to
refresh its source. The host must still check freshness. Keep the worked
example in the shared manual until a separate usability test justifies
cutting it.

**Counterexample.** A small model might repeatedly misread inclusive
line numbers and benefit from a longer worked example, while another
model already gets the boundary right. Revisit separate static texts
only if a controlled comparison against the best shared section finds
fewer incorrect outcomes or repair turns at an acceptable total cost.
Measure the cost of keeping the examples correct across releases.

If a later design pursues this, keep a single public index entry. Choose
only an eligible, explicitly bound text. Fall back to the common text if
permitted, otherwise report it unavailable without naming hidden choices.
Freeze the selected source, revision, reason and exact bytes with the
load. A model change leaves that history intact. A later explicit load
can select again. Share coverage only for the same resolved fragment
and revision, including the selected source identity. An alias, different
text with the same section key, or a model change alone must never stand
in for delivered bytes. Replay uses the original selection.
