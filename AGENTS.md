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
- [Bazel](docs/build.md) builds and tests the workspace. Run `just ci`
  before pushing. Warnings are errors, and `unsafe` is forbidden.
- Run `just coherence` for conventions and workspace layout. After fetching
  the base, `just coherence-base origin/main` runs `just conventions-diff`
  and `just dupes` against one commit.
  The [conventions test](crates/verona-core/tests/conventions/main.rs)
  explains how to record a rename or a new rule's existing findings.
- A lint exception is `#[expect(lint, reason = "...")]` on the smallest
  enclosing item, never `#[allow]`. Keep the exception for an approved native
  span update directly on its `record` call, including in observer tests.
- A `compile_fail` doctest names its error code, as in `compile_fail,E0308`,
  and has a compiling twin that differs only in the failing line.
- An error's message describes only its own layer. When a field holds
  another error, return it from `source()` and leave it out of the message.
  A wrapper that adds nothing uses `#[error(transparent)]`. Show an error
  with its causes through anyhow's `{:#}` or
  `verona_types::error::ErrorChain`.
- Return a failure or keep it as a source. Only "not found" becomes absence.
  Code that turns an error into `None`, a default or a fixed message says why
  at the site, in a comment or a lint's `#[expect]` reason. A `write!` into a
  `String` stays `let _ = write!(..)`, and the enclosing function has
  `#[expect(clippy::let_underscore_must_use, reason = "fmt::Write for String cannot fail")]`.
  For an `.ok()` or `Err(_) =>` on a file, object-store or Git read, the
  comment is `// absent-ok: <reason>` (R14).
- A library crate's public functions and public trait methods return a
  `thiserror` type, never `Result<_, String>` or `Result<_, &'static str>`.
  The conventions test follows type aliases to find these. Only `verona-cli`
  uses `anyhow`, and `deny.toml` rejects it elsewhere.
- Build a Tokio runtime only in `crates/verona-cli/src/runtime.rs`, and use
  `#[tokio::test]` in a test. Code that can use neither, such as the script
  worker or a test inside `proptest!`, goes in
  [R11's list](crates/verona-core/tests/conventions/rules/r11.rs) with its
  reason.
- Something owns the handle of each spawned task or thread, such as a
  `JoinSet` or an `AbortOnDropHandle`. The `#[expect]` on the spawn names the
  owner or says why detaching is correct.
- Reviewers, people and agents alike, apply [the review checklist](REVIEW.md)
  and the `REVIEW.md` of each crate the PR changes. Check both before you
  ask for review.
- Fetch the base and run `just dupes origin/main`. CI rejects new exact
  cross-crate copies of at least 50 tokens and five lines under `src`.
  Move copied code to one home. For a necessary copy, pair
  `// jscpd:ignore-start <reason, #issue>` with `// jscpd:ignore-end` in
  one file. Never nest ranges. `just coherence` checks the comments.
  [`just dupes-report`](README.md#duplicate-code) also shows
  same-crate and integration-test copies for review.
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

- `verona-types` depends on nothing in the workspace and uses only the
  dependencies on its allow-list: `blake3`, `proptest`, `secrecy`, `serde`,
  `serde_json`, `thiserror`, `toml` and `url`. Every crate may depend on it.
  `proptest`, `serde_json` and `toml` are dev-dependencies, for the property
  tests and the JSON and TOML round-trip tests. Its one I/O is
  `SystemClock`, the only sanctioned reader of the wall clock for a
  timestamp.
- `verona-model` and `verona-content` do no I/O. They depend on nothing in
  the workspace except each other and `verona-types`, and never name
  `SystemClock`; they take a `Clock` from their caller.
- Leaf crates never depend on `verona-core`.
- Keep `verona-log` independent of providers, `verona-telemetry` and
  `verona-core`. Check all direct dependencies, including dev-dependencies.
  Follow normal and build dependencies through the workspace, including
  optional and target-specific ones.
- Use `verona-log` for diagnostic events, spans and late fields. Follow
  [the contributor guide](docs/logging.md). Keep values in their types.
  State the invariant and test for any new disclosure. Keep credentials
  and raw content out of calls. Keep answers and protocol frames on
  their own output paths.
- The plain `log!` integration skips scoped subscribers. Reserve it for
  the reviewed bridge fixtures. Keep native logging and export dependencies
  in their [reviewed owners](crates/verona-core/tests/conventions/rules/r9/infrastructure.rs).
  This includes renamed, target, build and development declarations.
  Never enable `tracing/log` or `tracing/log-always`. The global bridge
  carries dependency records in the other direction.
- `verona-core` wires everything together.
- `verona-cli` depends on `verona-core` and is the only binary crate. Its
  binary is named `verona`.

`crates/verona-core/tests/workspace_layout.rs` checks these rules, so
`just ci` fails if a change breaks one. It also holds the allow-lists of
dependencies for `verona-types` and for the two pure crates.

## Types and shared definitions

- One concept has one definition. Check [the glossary](GLOSSARY.md) for the
  concept's name and type. Before adding a type or helper, follow the
  [owner search](.agents/skills/verona-coherence/SKILL.md) with
  `just owners <term>` and search by behavior too.
- A PR that adds, moves, renames or retires a type in the glossary's Types
  table updates its row in the same PR. A PR that moves or deletes a file
  updates each glossary that names it.
- Never copy a definition from another crate. Move it down instead.
- Add a pure helper that several crates share to `verona-types` only as a
  constructor or method of a type, such as `NormalizedPath::new`,
  `FrontMatter::split` or `ByteSize::from_len`, never as a free function. A
  helper that does I/O goes to the lowest crate that its users already
  depend on (#757).
- Use `verona_types::layout` for shared path components. Keep the Git
  remote suffix separate from the checkout marker. Codex and each
  Verona settings layer own their configuration filenames independently.
- A path policy checks every hop of symbolic-link resolution: the path as
  spelled, each link, where each one points and the final file. Drive the
  one walk, `verona_types::links::LinkWalk`. Never check only the two ends,
  and never follow links by hand (#869).
- A lookup of project settings, commands, hooks or workspace trust takes a
  `ConfigRoot`, never the working directory. Get one from
  `verona_instructions::config_root`. Only a test makes its own, with
  `verona_testkit::checkout::config_root` or `ConfigRoot::new` (R13).
- Ids that the data-model spec names come from `verona_model::id`. Other
  shared vocabulary comes from `verona-types`, whose crate documentation
  describes the two kinds of string newtype: tagging names and validated
  strings.
- A validating type keeps its field private and validates at construction
  and at every boundary: serde, configuration, CLI arguments, the wire and
  tool arguments.
- Use a tagging newtype where a value crosses crates or where one primitive
  carries two meanings.
- Hold an id in its newtype, a duration in `Duration` and a wall-clock
  instant in `Timestamp`, converting a string or number where it enters.
  A tuple struct's field is never `pub`.
- Keep each id in R1's `IDS` in the glossary's Types table, directly or
  through its generating macro. Record the definition file in the table
  and the public import in `crates/verona-core/tests/conventions/rules/r1.rs`.
- Use `BaselineTokens` for estimator counts before calibration and
  `BilledTokens` for predictions in provider units, usage, quotas,
  request caps and catalog limits. Use the
  [glossary's conversions](GLOSSARY.md#tokens)
  for whole requests and differences. Keep raw wire integers at the
  boundary. Convert on input and check narrowing on output.
- Put each `VERONA_*` variable that production code reads directly or sets
  for a child process in `RESERVED_ENV_VARS`
  (`crates/verona-config/src/layer.rs`). The configuration loader takes any
  other `VERONA_*` name for a setting.
- Convert a wire mirror in one place whose match names every variant, not
  field by field: a `From` impl where the orphan rule allows one, otherwise
  one function in the crate that converts.
- A secret never sits in a `String` field, or a collection of strings, of a
  type that derives `Debug`.
- Use `#[non_exhaustive]` only on types that Rust code outside the workspace
  matches, which today means `verona-protocol`. Elsewhere it only forces
  wildcard arms, which take in a new variant without a compile error. A
  struct may use it to force construction through a constructor, with a
  comment saying so.
- For an atomic internal move, update all callers and delete the old path
  in the same PR. Always move traits this way (#762).
- For a staged move, record the old path, replacement, remaining callers
  and retirement issue in the PR. Keep a `pub type` alias, a `pub const`
  pointing to its replacement or a `pub fn` forwarding to it, marked
  `#[deprecated(note = "use new_home::Item #N")]`. Never deprecate a
  re-export. Mark each remaining use with
  `#[expect(deprecated, reason = "#N")]` on the smallest enclosing item.
  Write the full old path in the code or, for a short name, associate it
  explicitly with `reason = "#N old_crate::module::Item"`. Delete the
  old path when its last caller moves, including test callers.
- Keep an unused public path only for a documented compatibility promise.
  Name that path, its replacement and retirement issue in one `R5.retire`
  exception in `ALLOWED` with count 1 and the reason it must remain.
- A dependency rule that forces duplication or type erasure is raised on
  the issue and revised. Do not work around it.

The conventions test, `crates/verona-core/tests/conventions/`, checks these
rules where they span crates, and its module docs list the rules it checks.
Fix a finding instead of adding it to the test's baseline. The baseline
only shrinks. Each `ALLOWED` entry needs a reason and the exact positive
count for one rule, subject and key from `just conventions-report`. Remove
the entry when the last matching finding goes away.

## Layout

- The workspace uses `members = ["crates/*"]`, so a new crate needs no root
  manifest edit. It needs a `BUILD.bazel`: copy a small one, such as
  `crates/verona-content/BUILD.bazel`.
- Run `just deps` to record a dependency change in `MODULE.bazel.lock`.
- Every crate sets `lints.workspace = true` and has a crate-level doc comment.
- Each module file belongs to one issue, named in its doc comment. Write your
  code in the module files your issue owns. They are already declared in
  `lib.rs` (or `main.rs` for `verona-cli`), and the MVP-route crates already
  declare the dependencies their issues name, so most changes need no edit to
  `lib.rs`, a manifest, or `Cargo.lock`.
- Cargo's `unused_dependencies` lint, which `just cargo-checks` runs, is
  `deny`, so a crate declares a dependency only once its code uses it, and
  one that only tests use goes under `[dev-dependencies]`. The lint misses
  some unused entries, so R12 of the conventions test also fails on any entry
  that the crate's code never names. List an entry that has to stay unnamed, such as one that only
  turns on a feature, in the test's `ALLOWED`. `workspace_layout.rs` checks
  that a member uses every `[workspace.dependencies]` entry it does not list
  as an exception.

## Crate notes

Each crate has an `AGENTS.md` with the rules for working in it, a
`CLAUDE.md` that holds only `@AGENTS.md` as the root one does, a
`REVIEW.md`, and a `GLOSSARY.md` if it has words of its own. The
[crate map](#crate-map) links each crate's `AGENTS.md`.

- This file is authoritative. A crate's `AGENTS.md` only adds rules for
  that crate, and never relaxes or restates one from here. If the two
  disagree, follow this file and fix the crate's file.
- Read a crate's `AGENTS.md` before you change the crate, unless your tool
  has already loaded it. As documented on 16 December 2026:
  - Claude Code loads a crate's `CLAUDE.md` when it starts in the crate, or
    once it reads, writes or edits a file there. Because the root has a
    `CLAUDE.md`, by default it reads `AGENTS.md` only through an
    `@AGENTS.md` import ([memory docs](https://code.claude.com/docs/en/memory),
    "How CLAUDE.md files load" and "AGENTS.md").
  - Codex reads `AGENTS.md` only from the Git root down to its working
    directory, once when it starts, so it sees a crate's file only when
    started in the crate, as with `codex --cd crates/<crate>`
    ([AGENTS.md guide](https://learn.chatgpt.com/docs/agent-configuration/agents-md),
    "How Codex discovers guidance").
  - Verona reads both files in each directory from the project root down
    to its working directory when a session starts, and those down to
    another directory once a file tool reaches it
    (`crates/verona-instructions/src/discover.rs`).
- Every tool reads a crate's file after this one. Codex lets the later file
  override, and Claude Code may follow either of two conflicting
  instructions, so neither resolves a conflict in this file's favor.
- Codex (by default) and Verona (`DEFAULT_CAP_BYTES`) keep at most 32 KiB
  of instructions in total and cut the closest file first, so a crate's
  file goes before this one. Keep this file short, and each crate's
  `AGENTS.md` under 3 KiB.
- A PR that changes a crate's ownership or invariants updates its
  `AGENTS.md`. A PR that fixes the code behind a "Today ... (#N)" clause
  deletes the clause.
- `crates/verona-core/tests/workspace_layout.rs` fails when a crate lacks
  `AGENTS.md` or `REVIEW.md`, when its `AGENTS.md` reaches 3 KiB, or when
  its `CLAUDE.md` holds anything but `@AGENTS.md`. Keep exactly one link
  per crate in the crate map and the root review index. The root glossary
  index links once to each crate that has a `GLOSSARY.md`. The same test
  checks all three indexes against workspace members and their files.

A crate's `AGENTS.md` is titled `# Agent notes: <crate>` and says in one
line that this file applies first. Then come these headings, in this
order, leaving out any that would be empty. Each bullet tells the reader
what to do or not to do. Repeat nothing from the crate's other notes, and
cite a path from the repository root and an item name, not a line number.

- `## Ownership`: what the crate owns, and what it must call in another
  crate rather than copy.
- `## Rules`: its invariants and the sharp edges agents have hit, each
  written as a rule. Where code breaks one, add "Today", what the code
  does, and the issue that fixes it.
- `## Types`: the [glossary](GLOSSARY.md) types for the concepts it handles.
- `## Tests`: where its tests live, `bazel test //crates/<crate>/...`,
  `bazel build --config=lint //crates/<crate>/...`, and any `just` recipe
  it needs.
- Last, a line that links its `REVIEW.md`, and its `GLOSSARY.md` and
  `README.md` where they exist.

## Crate map

| Crate | Purpose |
| --- | --- |
| [`verona-types`](crates/verona-types/AGENTS.md) | Shared vocabulary types, the macros that define them, and the clock. No I/O but the wall clock. |
| [`verona-model`](crates/verona-model/AGENTS.md) | Data model: ids, events, entry tree, scopes, reducer. No I/O. |
| [`verona-content`](crates/verona-content/AGENTS.md) | Canonical content blocks. No I/O. |
| [`verona-store`](crates/verona-store/AGENTS.md) | Journal, object store, projections, sessions. |
| [`verona-provider`](crates/verona-provider/AGENTS.md) | Provider interface, SSE, partial JSON, HTTP, retry. |
| [`verona-provider-anthropic`](crates/verona-provider-anthropic/AGENTS.md) | Anthropic Messages adapter. |
| [`verona-provider-openai`](crates/verona-provider-openai/AGENTS.md) | OpenAI Responses adapter. |
| [`verona-provider-compat`](crates/verona-provider-compat/AGENTS.md) | OpenAI-compatible adapter. |
| [`verona-provider-cloud`](crates/verona-provider-cloud/AGENTS.md) | Bedrock, Vertex, Azure transports. |
| [`verona-catalog`](crates/verona-catalog/AGENTS.md) | Model catalog. |
| [`verona-roles`](crates/verona-roles/AGENTS.md) | Roles, preferences, runtime resolution. |
| [`verona-decision`](crates/verona-decision/AGENTS.md) | Decision model types and backends. |
| [`verona-credentials`](crates/verona-credentials/AGENTS.md) | Secrets, key resolution, keychain, OAuth. |
| [`verona-tokens`](crates/verona-tokens/AGENTS.md) | Token estimation. |
| [`verona-prompt`](crates/verona-prompt/AGENTS.md) | Templates, system prompt, notices, attachments. |
| [`verona-instructions`](crates/verona-instructions/AGENTS.md) | AGENTS.md and CLAUDE.md loading. |
| [`verona-context`](crates/verona-context/AGENTS.md) | Model limits, output spill, cache placement, compaction. |
| [`verona-tools`](crates/verona-tools/AGENTS.md) | Tool trait, registry, schemas, results. |
| [`verona-tools-fs`](crates/verona-tools-fs/AGENTS.md) | Read, edit, write, glob, list, grep. |
| [`verona-tools-patch`](crates/verona-tools-patch/AGENTS.md) | Patch tool. |
| [`verona-tools-web`](crates/verona-tools-web/AGENTS.md) | Web fetch and search. |
| [`verona-tools-session`](crates/verona-tools-session/AGENTS.md) | Plan, ask-user, wait. |
| [`verona-process`](crates/verona-process/AGENTS.md) | Process trees: spawn, kill the tree, run to a deadline. |
| [`verona-exec`](crates/verona-exec/AGENTS.md) | Execution environment, process manager, shell tools. |
| [`verona-permissions`](crates/verona-permissions/AGENTS.md) | Rules, modes, approvals, path protection, trust. |
| [`verona-sandbox`](crates/verona-sandbox/AGENTS.md) | OS sandbox and network proxy. |
| [`verona-checkpoint`](crates/verona-checkpoint/AGENTS.md) | File checkpoints and git. |
| [`verona-config`](crates/verona-config/AGENTS.md) | Layered configuration and storage paths. |
| [`verona-mcp`](crates/verona-mcp/AGENTS.md) | MCP client. |
| [`verona-skills`](crates/verona-skills/AGENTS.md) | Agent Skills. |
| [`verona-hooks`](crates/verona-hooks/AGENTS.md) | Hooks. |
| [`verona-commands`](crates/verona-commands/AGENTS.md) | Slash commands and agent definitions. |
| [`verona-script`](crates/verona-script/AGENTS.md) | Script runtime. |
| [`verona-lsp`](crates/verona-lsp/AGENTS.md) | LSP manager and tools. |
| [`verona-syntax`](crates/verona-syntax/AGENTS.md) | Tree-sitter and command parsing. |
| [`verona-protocol`](crates/verona-protocol/AGENTS.md) | Client events, commands, wire protocol. |
| [`verona-log`](crates/verona-log/AGENTS.md) | Opt-in logging representations and privacy rules. |
| [`verona-log-macros`](crates/verona-log-macros/AGENTS.md) | Logging syntax and generated calls through the facade. |
| [`verona-telemetry`](crates/verona-telemetry/AGENTS.md) | Log setup and sinks, spans, OpenTelemetry, usage. |
| [`verona-testkit`](crates/verona-testkit/AGENTS.md) | Scripted model, replay, golden helpers, scenarios. |
| [`verona-core`](crates/verona-core/AGENTS.md) | The engine: loop, scheduler, scope tools, API. |
| [`verona-cli`](crates/verona-cli/AGENTS.md) | The `verona` binary: run, inspect, doctor. |
| [`verona-acp`](crates/verona-acp/AGENTS.md) | Agent Client Protocol adapter. |
