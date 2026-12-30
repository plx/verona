# Local Agent Skills

A skill is a directory containing a `SKILL.md` manifest. Its YAML frontmatter requires a name that matches the directory and a nonempty description. Verona supports the optional license, compatibility, metadata and allowed-tools fields. The parser preserves the Markdown following the YAML delimiter. Paths and tool names in a manifest are data until a host chooses to use them. [Agent Skills specification](https://agentskills.io/specification)

## Discovery order

Pass an ordered slice of `Root` values and a [discovery gate](../../docs/configuration.md#which-skills-commands-and-agent-profiles-load) to `discover::discover`. The first eligible, valid manifest for each name wins when the host captures a snapshot. The [CLI](../verona-cli/src/skills.rs) combines native roots with [`SearchPlan::harness_layouts`](../verona-instructions/src/layouts.rs) in this order.

1. Starting in the working directory and moving up to the project root, search each directory's `.verona/skills`, `.agents/skills`, `.codex/skills` and `.claude/skills`. A closer directory wins even over a native skill in a parent.
2. Search `skills` under Verona's user configuration directory, then `~/.codex/skills`, `~/.claude/skills` and `~/.agents/skills`.

Absolute `CODEX_HOME` and `CLAUDE_CONFIG_DIR` values replace the corresponding user directories. The [compatibility switches](../../docs/configuration.md#other-harness-layouts) skip disabled sources at both levels. Verona's native roots remain enabled.

Each immediate package directory is checked for `SKILL.md`, with `skill.md` accepted as a fallback. Discovery returns every distinct valid manifest in search order, including separate packages that share a name. Each problem identifies the path and the failing constraint. Symlinked packages must resolve inside the boundary of their search root. The normal project boundary is the repository, so packages can share instructions from a common project directory.

## Catalog snapshots

`Snapshot::capture` records each available source and its immutable manual reference. It identifies earlier winners, shadowed sources and lines omitted by a byte limit. The model-visible index sorts selected names and includes complete descriptions. A line that will exceed the budget can be skipped while later, shorter lines still fit. The SDK accepts a byte limit with `RequestPreamble::index_skills`. Headless sessions use 8,192 bytes, including the heading and newlines.

The epoch's stored preamble includes `skill_catalog_ref` and the selected metadata. Read the corresponding invocation's `request_ref` for the exact transmitted listing. Each manual retains the original source even after the manifest is edited or removed. [Agent Skills catalog and progressive disclosure](https://agentskills.io/client-implementation/adding-skills-support)

## Literal manuals

`RequestPreamble::imported_manual` returns the winning skill's original
source location, listing decision and manual reference. The reference
selects the complete captured `SKILL.md` as one literal fragment, including
its front matter. Its `allowed-tools` line alone grants no permission.

Hosts can also register a native `MANUAL.md` from a
[captured package](../../docs/configuration.md#native-package-discovery).
With no front matter the whole body is the manual. The optional header
accepts a short name, a one-line description and an ordered section list.
Declare each section file as an asset in `package.yaml`.

```markdown
---
name: guide
description: Choose a range or a matching window.
sections:
  - key: windows
    description: How overlapping windows merge.
    source: sections/windows.md
---
Example command /review {{ path }}
```

Use `FrozenPackages::manual` for a public label or `manual_dependency`
for a command or tool's own reference. Registration validates the entire
manual. `select(None)` returns the body and all sections in author order.
Selecting a key returns only its section. A repeated key or file, missing
asset, blank body, invalid UTF-8 or unsupported header field fails registration.
The example command and braces above remain literal. Neither a section nor
the body accepts arguments. Recording the fragments loads no tools.

A host can bind public manuals to aliases when it freezes the package
selection. An eligible model can then use `load_skill` with
`{"manual":"reader","section":"selection"}`. Omit `section` for the whole
manual. The engine lists complete lines within the space left in the
capability listing budget. A known alias that did not fit still works.
A child without `load_skill` receives no listing. Registration limits
the total body bytes across distinct manuals to the package capture
limit of 32 MiB, counting shared section files in each manual that uses them.

The engine resolves each alias to the same immutable fragment references
on every use. It appends missing fragments together and checks the selected
path and the previous request's source map for coverage. Folding removes
local loads. Command openings record all required references for retry
and compaction, including inherited fragments. Each visible body appears
once. Loading literal guidance grants no permissions and activates no tool.

## Activation and bundled files

The engine registers `load_skill` when the frozen catalog has available packages. Calling it with `{"name":"guide"}` loads the winning manifest as a region-scoped capability. A known name omitted by the listing budget can also be loaded. Each startup records the physical directory that owns the package. After activation, use `read` with a `skill://guide/references/file.md` path, or use `shell` to run a bundled script from the recorded directory. These operations use the normal execution environment, approvals and path protections. The environment must make the package directory accessible for file or script operations.

## Scoped activation experiment

New epochs with the native loader and both scope tools can advertise an
optional `skill` argument on `scope_enter`. The engine appends its manual
to the entered region in the same transition as the opening acknowledgment.
Closing replaces the region with the result for the original call.
The proposal still needs normal lifecycle and tool permission checks.

Run `bazel test //crates/verona-core:engine_api_test --test_arg=scoped_skill_body_leaves_context --test_arg=--nocapture --test_output=all`
to compare compact JSON bytes of the final request's conversation items.
The fixture repeats a 30-byte instruction 256 times. On macOS, a plain
load grew from 777 to 8,457 bytes. After a scoped finish, both requests
used 428 bytes. The test checks that all 7,680 added bytes disappear.
Paths can affect the baseline. This measures retained conversation only,
excluding the preamble and the cost of opening and closing a scope.

## Requested permissions

`allowed-tools` lists the rules a skill requests. The optional host
[skill allowance policy](../../docs/configuration.md#skill-allowances)
preapproves exact rules for a particular manifest. The scheduler records
the intersection with the frozen request as a scoped grant. It checks the
active entry, winning package and current host approvals before applying
each grant. Default policy grants nothing.

## Validator conformance

Run `bazel test //crates/verona-skills:reference_test` to compare Verona and the upstream `skills-ref validate` CLI on each fixture. Bazel supplies Python and the pinned validator. A validator execution error also fails the check. `//crates/verona-skills:conformance_test` checks the same corpus against the expected results without the validator. `just ci` runs both.

The tested Agent Skills specification and validator share revision `83021e2be457a9b6679148719c1f6074f0ad975e` (November 4, 2026). [`MODULE.bazel`](../../MODULE.bazel) pins the source archive digest, and the [reference requirements](tests/reference/requirements.txt) pin the dependency versions. Update the revision and digest together and rerun the differential corpus when adopting a new specification. [Tested specification and reference code](https://github.com/agentskills/agentskills/tree/83021e2be457a9b6679148719c1f6074f0ad975e)
