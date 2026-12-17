# Working on Verona

Verona is a coding-agent harness written in Rust. This file is the working
agreement for every contributor and agent session. The master epic (#3)
tracks the build, and each task issue names the crate and files it owns.

## Working agreement

- A PR that changes user-visible behavior updates the relevant page in [the documentation](docs/README.md).
- An issue may land in more than one PR. Each PR for an earlier slice says
  `Part of #N`, and the PR that completes the issue says `Closes #N`. A
  "Depends on" entry names a whole issue: when work needs only part of
  another issue, that part is its own issue.
- Stay inside the crate and files the issue names. If you must change
  something elsewhere, keep it minimal and call it out in the PR. You may
  also move an existing definition to its canonical home, such as
  `verona-types` or the lowest crate that all its users already depend on,
  when the move is mechanical: the definition moves as it is and its users
  follow. List each such move in the PR. A move that is not mechanical
  needs a follow-up issue.
- Run `just ci` before pushing. Warnings are errors, and `unsafe` is
  forbidden.
- A lint exception is `#[expect(lint, reason = "...")]` on the smallest
  enclosing item, never `#[allow]`.
- Reviewers, people and agents alike, apply [the review checklist](REVIEW.md)
  and the `REVIEW.md` of each crate the PR changes. Check both before you
  ask for review.
- CI fails a PR that adds a copy of 50 or more tokens of code that another
  crate already has. The fix is to move the code to one home, and `just dupes`
  runs the same check locally. A copy that has to stay is wrapped in
  `// jscpd:ignore-start <reason, #issue>` and `// jscpd:ignore-end`.
- Add dependencies through `[workspace.dependencies]` in the root
  `Cargo.toml`, at the versions the epics name unless there is a reason, and
  say why in the PR. Crate manifests refer to them with `workspace = true`.
- Implement the data model spec as written. If it looks wrong or incomplete,
  comment on the issue instead of redesigning it in code.
- Check current documentation for any external API or crate before coding
  against it. Several of these moved during 2026.
- If an issue is larger than one session, land a coherent slice and file
  follow-up issues under the same epic.
- Do not copy from GPL sources. When porting Apache-2.0 code (for example,
  from Codex or goose), identify its source and license, retain required
  notices and attribution, and mark modified files. The upstream license
  continues to apply to that material.

## Dependency direction

- `verona-types` depends on nothing in the workspace, does no I/O and uses
  only the dependencies on its allow-list. Every crate may depend on it.
- `verona-model` and `verona-content` do no I/O. They depend on nothing in
  the workspace except each other and `verona-types`.
- Leaf crates never depend on `verona-core`.
- `verona-core` wires everything together.
- `verona-cli` depends on `verona-core` and is the only binary crate. Its
  binary is named `verona`.

`crates/verona-core/tests/workspace_layout.rs` checks these rules, so
`just ci` fails if a change breaks one. It also holds the allow-lists of
dependencies for `verona-types` and for the two pure crates.

## Types and shared definitions

- One concept has one definition. Check [the glossary](GLOSSARY.md) for the
  concept's name and type, and search the workspace, before you add a type
  or helper.
- A PR that adds, moves, renames or retires a type in the glossary's Types
  table updates its row in the same PR.
- Never copy a definition from another crate. Move it down instead.
- Ids that the data-model spec names come from `verona_model::id`. Other
  shared vocabulary comes from `verona-types`, whose crate documentation
  describes the two kinds of string newtype: tagging names and validated
  strings.
- A validating type keeps its field private and validates at construction
  and at every boundary: serde, configuration, CLI arguments, the wire and
  tool arguments.
- Use a tagging newtype where a value crosses crates or where one primitive
  carries two meanings.
- Convert a wire mirror of a type with one `From` impl, not field by field.
- A secret never sits in a `String` field of a type that derives `Debug`.
- Migrations use the deprecation ledger. The old path keeps working as an
  item marked `#[deprecated(note = "... #N")]`: a `pub type` alias for a
  type, such as `pub type Old = new_home::Type;`, a wrapper fn for a
  function, or a `pub const` for a constant. Not a `pub use`: rustc 1.100.1
  ignores `#[deprecated]` on a re-export, so uses through it neither warn
  nor fulfil an `#[expect(deprecated)]`. A trait cannot be aliased, so a
  moved trait has no deprecated path and its uses move in the same PR
  (see #762). Move the other uses in the same PR too, and mark any use that
  cannot move yet with `#[expect(deprecated, reason = "#N")]`. A deprecated
  use is a hard error under `-D warnings`, and an `expect` fails once its
  use is gone, so the ledger cleans up after itself.
- A dependency rule that forces duplication or type erasure is raised on
  the issue and revised. Do not work around it.

## Layout

- The workspace uses `members = ["crates/*"]`, so a new crate needs no root
  manifest edit.
- Every crate sets `lints.workspace = true` and has a crate-level doc comment.
- Each module file belongs to one issue, named in its doc comment. Write your
  code in the module files your issue owns. They are already declared in
  `lib.rs` (or `main.rs` for `verona-cli`), and the MVP-route crates already
  declare the dependencies their issues name, so most changes need no edit to
  `lib.rs`, a manifest, or `Cargo.lock`.
- The cargo lints `unused_dependencies` and `unused_workspace_dependencies`
  are off while the scaffold's dependencies wait for their code.

## Crate map

| Crate | Purpose |
| --- | --- |
| `verona-types` | Shared vocabulary types and the macros that define them. No I/O. |
| `verona-model` | Data model: ids, events, entry tree, scopes, reducer. No I/O. |
| `verona-content` | Canonical content blocks. No I/O. |
| `verona-store` | Journal, object store, projections, sessions. |
| `verona-provider` | Provider interface, SSE, partial JSON, HTTP, retry. |
| `verona-provider-anthropic` | Anthropic Messages adapter. |
| `verona-provider-openai` | OpenAI Responses adapter. |
| `verona-provider-compat` | OpenAI-compatible adapter. |
| `verona-provider-cloud` | Bedrock, Vertex, Azure transports. |
| `verona-catalog` | Model catalog. |
| `verona-roles` | Roles, preferences, runtime resolution. |
| `verona-decision` | Decision model types and backends. |
| `verona-credentials` | Secrets, key resolution, keychain, OAuth. |
| `verona-tokens` | Token estimation. |
| `verona-prompt` | Templates, system prompt, notices, attachments. |
| `verona-instructions` | AGENTS.md and CLAUDE.md loading. |
| `verona-context` | Model limits, output spill, cache placement, compaction. |
| `verona-tools` | Tool trait, registry, schemas, results. |
| `verona-tools-fs` | Read, edit, write, glob, list, grep. |
| `verona-tools-patch` | Patch tool. |
| `verona-tools-web` | Web fetch and search. |
| `verona-tools-session` | Plan, ask-user, wait. |
| `verona-exec` | Execution environment, process manager, shell tools. |
| `verona-permissions` | Rules, modes, approvals, path protection, trust. |
| `verona-sandbox` | OS sandbox and network proxy. |
| `verona-checkpoint` | File checkpoints and git. |
| `verona-config` | Layered configuration and storage paths. |
| `verona-mcp` | MCP client. |
| `verona-skills` | Agent Skills. |
| `verona-hooks` | Hooks. |
| `verona-commands` | Slash commands and agent definitions. |
| `verona-script` | Script runtime. |
| `verona-lsp` | LSP manager and tools. |
| `verona-syntax` | Tree-sitter and command parsing. |
| `verona-protocol` | Client events, commands, wire protocol. |
| `verona-telemetry` | Logging, spans, OpenTelemetry, usage. |
| `verona-testkit` | Scripted model, replay, golden helpers, scenarios. |
| `verona-core` | The engine: loop, scheduler, scope tools, API. |
| `verona-cli` | The `verona` binary: run, inspect, doctor. |
| `verona-acp` | Agent Client Protocol adapter. |
