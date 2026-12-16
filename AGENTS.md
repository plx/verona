# Working on Verona

Verona is a coding-agent harness written in Rust. This file is the working
agreement for every contributor and agent session. The master epic (#3)
tracks the build, and each task issue names the crate and files it owns.

## Working agreement

- A PR that changes user-visible behavior updates the relevant page in [the documentation](docs/README.md).
- One issue, one pull request. The PR description says `Closes #N`.
- Stay inside the crate and files the issue names. If you must change
  something elsewhere, keep it minimal and call it out in the PR.
- Run `just ci` before pushing. Warnings are errors, and `unsafe` is
  forbidden.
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

- `verona-model` and `verona-content` do no I/O. They depend on nothing in
  the workspace except each other.
- Leaf crates never depend on `verona-core`.
- `verona-core` wires everything together.
- `verona-cli` depends on `verona-core` and is the only binary crate. Its
  binary is named `verona`.

`crates/verona-core/tests/workspace_layout.rs` checks these rules, so
`just ci` fails if a change breaks one.

## Types and shared definitions

- Use `#[non_exhaustive]` only on types that Rust code outside the workspace
  matches, which today means `verona-protocol`. Elsewhere it only forces
  wildcard arms, which take in a new variant without a compile error. A
  struct may use it to force construction through a constructor, with a
  comment saying so.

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
| `verona-context` | Accounting, output spill, cache placement, compaction. |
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
