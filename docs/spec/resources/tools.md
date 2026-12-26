# Tool modes and progressive disclosure

**Design proposal** · [Design index](README.md) · [Tracking issue #1573](https://github.com/plx/verona/issues/1573)

A tool groups operations with a common purpose and compatible effects. A **mode** is a complete, independently callable signature. A **view** presents the evidence produced by a call. Matching text with surrounding context merits a mode. The count of leading lines is an argument. A preferred heading style belongs to a view. A deletion belongs to a separate operation.

## Static declaration

A tool declares a name, short instructions, supported platforms, execution binding, named input and output schemas, modes, and optional manuals, examples and error codes. Several tools may share an executable with different fixed argument vectors. Use a native implementation, an existing MCP adapter or the [supervised process profile](execution.md) as appropriate. A package cannot claim a trusted built-in identity. Here is the proposed mode table for a host-provided reader, omitting launch details.

```yaml
name: read
description: Read lines. Matching windows are available through read.matches.
manual: ":manual"
input_schemas:
  default: schemas/read.json
  matches: schemas/matches.json
  ranges: schemas/ranges.json
output_schemas:
  default: schemas/excerpt.json
  windows: ":records"
modes:
  default: {input: default, output: default, view: ":excerpt"}
  matches:
    description: Find literal matches and merge overlapping source windows.
    input: matches
    output: windows
    manual: ":advanced"
    view: ":windows"
    exposure: deferred
  ranges: {input: ranges, output: windows, view: ":windows", exposure: deferred}
```

`:excerpt` would be an additional private view in the [package example](packages.md). `ranges` illustrates reuse and can wait. A simple external tool needs only a static manifest, two inline schemas, one default binding and an executable. A string output gets direct text presentation.

- Require exactly one `default` mode and an input and output named `default`. The default binds both and uses the unqualified tool name. Reject `read.default` as a second spelling. Additional modes select one declared pair each. The caller cannot swap schemas, pass a second mode selector, or set an ambient mode. Never infer behavior from which schema happens to accept a value.
- Require unique mode names without dots, checked references, compatible view/result identities and an unambiguous implementation on each supported platform. Use the [resource resolver](packages.md) for package references. A mode may refine the tool's behavior within the host's policy. Treat unknown sources conservatively.
- Keep `read.matches` a logical callable. It maps to `@builtin//read:tool` plus `matches`. Use the existing [tool registry](../../../crates/verona-tools/README.md), including its source trust and qualified-name rules. Keep model variants distinct from modes. Do not repurpose `mcp__` or split external names on a dot. [#765](https://github.com/plx/verona/issues/765), [#766](https://github.com/plx/verona/issues/766) and [#767](https://github.com/plx/verona/issues/767) own built-in identity, capabilities and qualified names.

## Request lifecycle

1. **Register.** Check the static inventory, [schemas](schemas.md), optional manuals and [views](views.md) before publishing. Bind the package revision with its dependencies. Separate installed resources, permitted discovery, actual request exposure and authorization of a specific call.
2. **Advertise.** Offer the compact default input and a concrete cue about matching windows. Omit deferred definitions, manuals and full output schemas. The index may expose a description without a callable. Apply child restrictions and provider budgets before listing. Preserve the existing small-model option to defer even the default.
3. **Activate.** Search the eligible frozen inventory through [tool search](../../../crates/verona-context/src/tool_search.rs). Commit a region capability for the exact selected mode. A static manual or section may be requested separately. Neither step grants permission. A search and a call in the same batch see the same pre-search context.
4. **Project.** On the next request include only that mode's [reachable input](schemas.md), as a native definition where supported or through the existing `call_tool` fallback. Maintain a collision-checked, reversible per-request map between provider names, qualified sources and bound modes. Reject unmatched or ambiguous replies. Never reverse a blind punctuation replacement.
5. **Dispatch.** Resolve fallback envelopes before target authorization. Require that the target belonged to the generating request. Validate arguments, apply allowed hook changes, revalidate, check effective authority and run the bound implementation. Honor current revocation. A newly registered package cannot take over an outstanding call. Validate success before presentation.
6. **Fold.** Remove the region's loads and aliases, preserving inherited definitions and the result reference when retained. Restore visibility from the selected path on rewind or restart. Keep call/result pairs in retained traces valid without granting a new call. Reuse captured provider requests for replay.

## Reader experiment

Keep the current everyday `read` surface stable. Use its existing path, watch, policy, encoding and size rules. Pilot `read.matches` on one captured UTF-8 text input. Require a nonempty list of nonempty, case-sensitive literal patterns. Match any pattern within each line. Optional `before` and `after` are nonnegative counts, interpreted as zero by this mode when absent. Clamp to the captured range, merge overlapping inclusive windows in source order and deduplicate hit lines. Keep one-based coordinates, source identity and original text. Refuse unsupported binary or invalid input with a defined error. Report a partial scan or unstable source explicitly. Never infer that no match exists beyond what was scanned.

For hits on lines 3, 5 and 10 with one line on either side in a ten-line file, expect windows 2–6 and 9–10 with hits [3, 5] and [10]. Compare a complete empty scan, a stopped scan and a complete scan with one window hidden by the view. Compare concurrent default and advanced calls, a denied file, a restricted child, an adapter name collision and a late reply after refresh. Run the [headless experiment](README.md#headless-experiment) before adding more modes.
