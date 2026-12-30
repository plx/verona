# Review checklist

Apply this list to every pull request in this repository, whether you are a
person or a coding agent. Then apply the `REVIEW.md` of each crate the PR
changes ([Crate review notes](#crate-review-notes)). Authors check both
before they ask for review.

- Every item should hold. When one does not, request a change, or ask the
  PR to say why the item does not apply.
- Each check links to its rule, implementation or tracking issue.
- "Today" names existing code that breaks the rule. Do not ask a PR to fix
  that code unless its issue owns it, and do not accept a new instance.
- `just ci` checks formatting, clippy, tests, docs and the dependency rules
  in `crates/verona-core/tests/workspace_layout.rs`. This list covers what
  it cannot see.

## Scope

- The PR changes only the crates and files its issue names. An edit
  elsewhere is minimal and called out in the PR.
  ([AGENTS.md](AGENTS.md#working-agreement))
- The PR says `Closes #N` only if it completes issue N. A PR for an
  earlier slice says `Part of #N`. For sliced work, match each remaining
  item to a landed change and test, an agreed deferral with a linked
  owner, or a reason to keep the issue open. Check the combined tree
  after rebasing and verify the result on main before updating checklists.
  ([AGENTS.md](AGENTS.md#working-agreement))
- Run [`just review-issue N`](.github/scripts/review-issue.py) to check
  planned changes, deprecations, lint expectations and
  clone suppressions. It needs Git and Python 3.8 or later. Read historical
  references in context. The same advisory report appears in the CI
  summary for closing keywords in PR prose. A clean report alone does
  not establish completion.
- The PR lists each mechanical move of an existing definition to its
  canonical home, and the moved definition is unchanged. A move that is not
  mechanical gets a follow-up issue instead.
  ([AGENTS.md](AGENTS.md#working-agreement))
- A new module file's doc comment names the issue that owns it.
  ([AGENTS.md](AGENTS.md#layout))
- A new dependency is in `[workspace.dependencies]` in the root
  `Cargo.toml`, the crate refers to it with `workspace = true`, and the PR
  says why. ([AGENTS.md](AGENTS.md#working-agreement))
- Code ported from an Apache-2.0 source, such as Codex or goose, names its
  source and license, keeps the required notices and is marked as modified.
  Nothing comes from a GPL source.
  ([AGENTS.md](AGENTS.md#working-agreement))

## Build and docs

- `just ci` passes, and the PR says so.
  ([AGENTS.md](AGENTS.md#working-agreement))
- A PR that changes Markdown or a workflow also passes [`just lint`](justfile).
  Typos, whitespace and actionlint run there and in CI's
  [`hk` job](.github/workflows/ci.yml), outside `just ci`.
- A user-visible change, such as a flag, an output, a configuration key, a
  protocol message or a tool's behavior, updates its page in
  [the documentation](docs/README.md). A new page gets a row there.
  ([AGENTS.md](AGENTS.md#working-agreement))

## Types and shared code

- New code uses the name and type that [GLOSSARY.md](GLOSSARY.md) gives
  each concept. No new `String`, `&str` or integer field or parameter
  carries a concept that has a type. Where the glossary's type is still
  `String`, follow the code until the issue in its Planned change column
  lands.
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions))
- A PR that adds, moves, renames or retires a type in the
  [Types table](GLOSSARY.md#types), or changes its text form, updates its
  row. A new concept that crosses crates gets a glossary term.
  ([GLOSSARY.md](GLOSSARY.md#how-it-stays-current))
- No type, helper, constant, macro or test fixture is copied from another
  crate. Search the workspace for the name and for the logic. Shared code
  moves down, to `verona-types` or the lowest crate its users depend on.
  For example, both startup and `doctor` rely on `verona-mcp` for MCP
  manifest parsing and enablement (`crates/verona-mcp/src/config.rs`).
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions))
- An atomic move deletes the old path. A staged move names the old path,
  replacement, remaining callers and retirement issue. Check each
  `#[expect(deprecated)]` against the actual item it uses, including short
  names and test code. The last caller's PR removes the alias, constant or
  forwarding function. A public compatibility exception names one path
  and explains which clients still need it. Never deprecate a re-export.
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions))
- A value with a rule is checked by its type where it enters: serde,
  configuration, CLI arguments, the wire or tool arguments. It is not
  checked later, where it is used.
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions))
- A size or limit names its unit, and code enforces it in the unit it
  advertises: bytes, characters, lines or tokens. A schema's `maxLength`
  counts characters. ([GLOSSARY.md](GLOSSARY.md#bytes-characters-and-lines))
- Offline estimates use `BaselineTokens`. Predictions, usage and limits in
  provider units use `BilledTokens`. A whole request converts with
  `InputEstimate::at_baseline`, or `as_uncalibrated_billed` without an
  observation. Marginal conversions apply only to differences. Wire fields
  keep their integer widths and convert at the boundary, rejecting overflow.
  Preserve the model spec's numeric records and the `u128` sums in
  `UsageTotals`.
  ([GLOSSARY.md](GLOSSARY.md#tokens))
- Code picks behavior from what a thing declares, such as adapter metadata,
  tool metadata or a catalog entry, not by comparing its id or name with a
  string. One exception is allowed: `recorded_dialect`
  (`crates/verona-core/src/scope_tools/materialize.rs`) falls back to the
  adapter id for an invocation input recorded before #920, which has no
  `wire_dialect`. ([GLOSSARY.md](GLOSSARY.md#provider))

## Errors

- No `.ok()`, `.ok()?`, `map_err(|_| ..)`, `let _ =` or `Err(_) =>` turns a
  failure that a user or the model should hear about into absence, a default or
  a different error. Only "not found" becomes absence. For example,
  `git_state` in [CLI setup](crates/verona-cli/src/run/setup.rs) distinguishes
  `GitFacts::NoRepository` from `GitFacts::Unavailable`.
- A deliberate discard says why at the site, in a comment or an
  `#[expect(.., reason = "...")]`. Clippy finds `map_err(|_| ..)` and
  `let _ =`, and the conventions test an `.ok()` or `Err(_) =>` on a file,
  object-store or Git read. No check finds the other forms, such as
  `let Ok(..) else`, or judges a reason.
  ([R14](crates/verona-core/tests/conventions/rules/r14.rs))
- An error keeps its cause as `source()`. Its message describes only its own
  layer and does not interpolate the value `source()` returns. A wrapper that
  adds nothing is `#[error(transparent)]`. Code that shows an error to a
  person, a client or the model shows its causes too.
  ([Error messages and chains](GLOSSARY.md#error-messages-and-chains))
- A library crate's public functions and public trait methods return a
  `thiserror` type, not `anyhow::Error`, `String` or `&'static str`. `anyhow`
  is for `verona-cli` only, which the `[bans]` list in [deny.toml](deny.toml)
  enforces. The conventions test finds a string, also behind a type alias. It
  does not see a function that a macro generates.
  ([AGENTS.md](AGENTS.md#working-agreement),
  [R10](crates/verona-core/tests/conventions/rules/r10.rs))

## Async code

- Async code does no blocking file, SQLite, file-lock, fsync or process work on
  a runtime worker. It runs that work in `tokio::task::spawn_blocking`, as
  `persist_approval` in `crates/verona-core/src/scheduler.rs` does, or on a
  dedicated thread. The engine keeps synchronous session commits on the
  blocking pool. It polls each writer turn there with `off_workers` and
  uses `run` for individual operations such as opening a session
  ([engine blocking helpers](crates/verona-core/src/api/engine/blocking.rs)).
  Check other callers separately. [clippy.toml](clippy.toml) bans `File::lock`
  and `File::lock_shared`, so each `#[expect]` for them says what keeps the
  wait off a worker.
- The reason on each `#[expect]` for `tokio::spawn` or `std::thread::spawn`
  is true of the code: it names what awaits, joins or aborts the work, or why
  nothing needs to. ([AGENTS.md](AGENTS.md#working-agreement),
  [clippy.toml](clippy.toml))
- A new entry in [R11's list](crates/verona-core/tests/conventions/rules/r11.rs)
  of code that builds a Tokio runtime says why `#[tokio::test]` or
  `crates/verona-cli/src/runtime.rs` cannot serve there.

## Paths

- A policy that decides whether a tool may touch a path checks every hop of
  symbolic-link resolution. It drives
  [`LinkWalk`](crates/verona-types/src/links.rs), so there is one walk and one
  limit on links. It refuses a path whose hops it cannot all check. Its tests
  include a chain of links that passes through a place it guards and leads
  back out, and a workspace that is itself reached through a link.
  A check that matches names, such as a permission rule or an ignore file,
  matches the full name that each hop gives the file (`Hop::names`).
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions),
  [#869](https://github.com/plx/verona/issues/869))
- A permission rule on a path is held against the path as given, the
  canonical path and [`CheckedPath::route`](crates/verona-permissions/src/paths.rs).
  On the route only deny and ask rules count.
- Whether the model may see a path is
  [`PathVisibility`](crates/verona-tools-fs/src/visibility.rs)'s answer alone. A
  tool that takes, lists or reports a path asks the session's one value, and
  no other code reads an ignore file to decide it. The scheduler asks it before
  it asks a person to approve a call. The file tools and `lsp` ask again when
  they run.
  ([#869](https://github.com/plx/verona/issues/869),
  [#873](https://github.com/plx/verona/issues/873))

## Secrets

- Hold an API key or OAuth token in `verona_types::secret::Secret`,
  never in a `String` or collection field of a type that derives
  `Debug`. The manual `Debug` for the cassette `Redactor`
  (`crates/verona-testkit/src/cassette.rs`) prints only the secret count
  for that field.
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions),
  [GLOSSARY.md](GLOSSARY.md#secrets))
- Expose a secret only to send it, as in a request header or a child's
  environment, or to match it for redaction. Keep escaped spellings in
  `Secret` inside `verona_types::secret::Scrubber`. No secret reaches a log,
  a formatted message, an error, the journal, a snapshot or a cassette.
  ([GLOSSARY.md](GLOSSARY.md#secrets))
- A parser's error message (serde, TOML) can quote the value it rejected.
  For sensitive values, keep the key and location and omit both the message
  and the original `-c` argument. For a section with free-form values,
  `Config::section` does this and keeps only what was expected.
  ([#791](https://github.com/plx/verona/issues/791))

## Logging

- Follow a [diagnostic](docs/logging.md) from the original value to the
  first observer. Check the message, fields and late updates before
  scrubbing. Keep operator reports and protocol frames separate.
- For a promotion, review every constructor and the literal reason. For
  a correlation domain, check issuer separation, version, ordering and
  linkability. Verify the [approved representation](crates/verona-log/REVIEW.md)
  and a case that must stay hidden.
- Check any new adapter or [exported field](crates/verona-telemetry/REVIEW.md)
  against the actual sink. Account for each change to a
  [reviewed backend site](crates/verona-core/tests/conventions/rules/r9/infrastructure.rs).
  Run [the logging checks](docs/logging.md#check-the-change).

## Compatibility

- The PR names each stored or wire format it touches and says what must
  stay byte-identical: journal events and the SQLite schema, the object
  store, configuration files, the client protocol with its JSON Schema and
  TypeScript bindings, frozen catalogs, golden fixtures and cassettes. Data
  written before the PR still reads.
  ([spec 3.2](docs/spec/data-model.md#32-event-envelope),
  [spec 19](docs/spec/data-model.md#19-rust-realization-notes))
- A type that replaces a serialized `String` keeps its text form. A tagging
  name serializes as a bare string (`#[serde(transparent)]`). A validated
  string also checks on read, so the PR shows that values already stored or
  configured still pass.
  ([verona-types docs](crates/verona-types/src/lib.rs))
- The PR lists each regenerated snapshot, binding and generated table, with
  the reason, and the reviewer reads those diffs. The
  [generation recipes](justfile) (`just protocol-bindings` and
  `just config-reference`) and insta can bring files up to date even
  when a change breaks compatibility.

## Data model

- A change to anything [the data-model spec](docs/spec/data-model.md)
  defines cites its spec section. The code follows the spec as written. A
  departure is raised on the issue, and the spec edit lands first.
  ([AGENTS.md](AGENTS.md#working-agreement))

## Matches and lints

- `just conventions-diff origin/main` passes against the fetched base. For
  every annotated key, check the tracking issue and verify the same binding
  was renamed or the new rule also found it on the base. A reduction in
  one key cannot pay for an increase in another.
  ([Baseline changes](crates/verona-core/tests/conventions/main.rs))
- A `match` on an enum defined in this workspace has no `_ =>` arm unless the
  enum must keep `#[non_exhaustive]` (a `verona-protocol` type) or the arm
  fails closed. Such an arm has a comment saying what a new variant does there,
  as the wildcard arms over protocol enums in `crates/verona-acp/src/events.rs`
  do. ([AGENTS.md](AGENTS.md#types-and-shared-definitions))
- A new `#[non_exhaustive]` is on a `verona-protocol` type, which Rust code
  outside the workspace matches, or on a struct to force construction through a
  constructor, with a comment saying so.
  ([AGENTS.md](AGENTS.md#types-and-shared-definitions))
- A lint exception is `#[expect(lint, reason = "...")]` on the smallest item
  that needs it, never `#[allow]` and never crate-wide. An `expect` fails the
  build once its lint stops firing; an `allow` goes stale. Clippy's
  `allow_attributes` and the `lint_exceptions_are_expectations` test in
  `crates/verona-core/tests/workspace_layout.rs` enforce this. The one
  `#[allow]` left, on the fold harness that two crates compile in
  `crates/verona-model/tests/invariants.rs`, carries
  `#[expect(clippy::allow_attributes)]`.
  ([AGENTS.md](AGENTS.md#working-agreement), #723)

## Tests

- Each behavior the PR claims, including each failure and refusal path, has
  a test that fails without the change.
  ([#718](https://github.com/plx/verona/issues/718))
- A `compile_fail` doctest names its error code, as in `compile_fail,E0308`,
  and has a compiling twin that differs only in the failing line, as in
  `crates/verona-types/src/newtype.rs`. Stable rustdoc does not check why an
  example fails, and CI's `compile-fail-codes` job, on a pinned nightly, checks
  only its error code. ([AGENTS.md](AGENTS.md#working-agreement), #729, #849)
- A test that needs a directory uses `tempfile`, not a new hand-written
  `TempDir`. ([#756](https://github.com/plx/verona/issues/756))

## Crate review notes

Each crate's `REVIEW.md` lists the risks specific to that crate and links
back here. A crate with no specific risks says so in one line.

- [`verona-types`](crates/verona-types/REVIEW.md): no-I/O dependency list,
  spec-named types, each module's stated rules, macro output in every
  crate, exact equality behind `Borrow<str>`, absolute macro paths, secrets.
- [`verona-model`](crates/verona-model/REVIEW.md): spec first, recorded
  events and schema versions, raw fallback, no I/O and a pure reducer,
  constructors that prove a check, new ids and their prefixes, new event
  kinds in the store, shared test helpers.
- [`verona-content`](crates/verona-content/REVIEW.md): lossless round trips,
  recorded blocks, opaque content, typed fields that still read recorded
  values, provider binding.
- [`verona-store`](crates/verona-store/REVIEW.md): migrations, projection
  version, durability, stored form and writer lease, object media types, new
  event kinds and bundles, injected clock and typed ids, blocking calls.
- [`verona-provider`](crates/verona-provider/REVIEW.md): stream contract,
  retry class, stored invocation formats, credentials in headers, HTTP
  client policy, rate-limit dimensions, WebSocket error causes.
- [`verona-provider-anthropic`](crates/verona-provider-anthropic/REVIEW.md):
  adapter version, lowering records and thinking replay, error classes,
  model capability tables, media types, stream passthrough and goldens,
  credentials in logs, 32-bit request caps.
- [`verona-provider-openai`](crates/verona-provider-openai/REVIEW.md):
  adapter version, stateless bodies, OpenAI-only features, error
  classifier, wire indices, media types, 32-bit request caps.
- [`verona-provider-compat`](crates/verona-provider-compat/REVIEW.md):
  error redaction, Chat Completions stream errors, adapter versions,
  Gemini's 32-bit request caps, provider names, conversation state,
  loopback local servers, Open Responses acceptance tests.
- [`verona-provider-cloud`](crates/verona-provider-cloud/REVIEW.md):
  feature-gated checks, SDK error text, one request per dispatch, SDK
  credentials, envelope versions, extras key, Claude error classes.
- [`verona-catalog`](crates/verona-catalog/REVIEW.md): frozen catalog,
  snapshot updates, capability tables and model-id matches in adapters,
  model-id grammar, Bedrock profiles, atomic refresh, unknown costs.
- [`verona-roles`](crates/verona-roles/REVIEW.md): pure resolver, no
  silent fallback, built-in defaults, configuration errors, effort levels,
  provider meaning.
- [`verona-decision`](crates/verona-decision/REVIEW.md): no grants and
  escalation on failure, host-only backend settings, shared `[decision]`
  section, bounded replies, exact stored probabilities, credentials outside
  async code, SubQ cassette, test-only API.
- [`verona-credentials`](crates/verona-credentials/REVIEW.md): keyless
  errors that keep their kind, resolution order, keys held in `Secret`,
  stored names, fixed backend, owner-only files, blocking calls, OAuth
  endpoints and helpers, test-support feature.
- [`verona-tokens`](crates/verona-tokens/REVIEW.md): tokenizer family ids,
  baseline and billed counts, journaled calibration, estimator invariants,
  tokenizer choice.
- [`verona-prompt`](crates/verona-prompt/REVIEW.md): templates and their
  references, snapshot updates, pure assembly and block order, true
  environment facts, notice placement, confined and bounded attachments.
- [`verona-instructions`](crates/verona-instructions/REVIEW.md): import
  confinement, reported skips, bounded discovery, size cap, snapshot digest,
  environment reads, docs that match production.
- [`verona-context`](crates/verona-context/REVIEW.md): lossless spill and
  handle form, schema units, cache placement, epoch-bound tools, search
  and dispatch authority, blocking store calls, baseline token accounts.
- [`verona-tools`](crates/verona-tools/REVIEW.md): hints that grant access,
  registry order, qualified names, atomic source refresh, stored types and
  fingerprints, protocol mirrors, schema checks and argument parsing.
- [`verona-tools-fs`](crates/verona-tools-fs/REVIEW.md): read before write,
  I/O through the environment, walk filters and what the model may see, tools
  matched by name, byte-preserving edits, stable model-facing text, blocking
  work.
- [`verona-tools-patch`](crates/verona-tools-patch/REVIEW.md): paths
  authorized before writing, shared read records, Codex parity and upstream
  fixtures, line endings, size limit, stored edit policy.
- [`verona-tools-web`](crates/verona-tools-web/REVIEW.md): one fetch without
  redirects, approval for every call, untrusted content, bounded sizes,
  host-chosen search endpoint, frozen registration, hosted search tables.
- [`verona-tools-session`](crates/verona-tools-session/REVIEW.md): plan
  approval authority, stored plans, read-only hints, name matching in core,
  recorded answers, character limits.
- [`verona-process`](crates/verona-process/REVIEW.md): process-tree cleanup
  on exit, drop, timeout and shutdown, deadlines for draining output, safe
  spawning and credential helper output.
- [`verona-exec`](crates/verona-exec/REVIEW.md): backend contract,
  positional path pairs, process-tree kill, credential scrub order, confined
  shell, mounted guests and the Docker test, login snapshots, byte output.
- [`verona-permissions`](crates/verona-permissions/REVIEW.md): fail-closed
  decision order, path authorization, untrusted block labels, suggested
  rules and fallback, stored rules and trust records, protocol mirrors,
  remembered-approval writes, atomic Claude import, reserved managed
  layer.
- [`verona-sandbox`](crates/verona-sandbox/REVIEW.md): no self-confinement,
  separate `nono` workspace and `check.sh`, worker protocol version,
  fail-closed grants matched by operation id, pinned directories, egress
  proxy, host-only sandbox settings.
- [`verona-checkpoint`](crates/verona-checkpoint/REVIEW.md): isolated Git,
  untouched working repository, restore safety, capture failures, git
  inspection, stored descriptors, worktree removal.
- [`verona-config`](crates/verona-config/REVIEW.md): registered sections,
  section errors, host and trusted settings, stable project ids, identity
  errors, config root, path boundary, personal file and owner-only storage,
  environment variables.
- [`verona-mcp`](crates/verona-mcp/REVIEW.md): approved declarations,
  value-free errors, child environment and process tree, HTTP client and
  bearer scope, no replayed calls, untrusted server text, description ids
  and snapshots, checked server values.
- [`verona-skills`](crates/verona-skills/REVIEW.md): host-granted permits,
  boundary checks shared with commands, stored permits, name
  normalization, spec conformance, root order, frozen listing.
- [`verona-hooks`](crates/verona-hooks/REVIEW.md): no granted permission,
  stored and wire hook JSON, Claude command contract, trusted handlers,
  bounded handlers, command-free errors, production hook points.
- [`verona-commands`](crates/verona-commands/REVIEW.md): fail-closed Claude
  import, Claude tool groups, requested grants, template identity, MCP
  prompt names, precedence, discovery boundary.
- [`verona-script`](crates/verona-script/REVIEW.md): host-owned calls,
  limits that only shrink, snapshot format version, snapshot key, stub
  fingerprint, worker process, CI-only worker check.
- [`verona-lsp`](crates/verona-lsp/REVIEW.md): host-chosen servers,
  approved file only, UTF-16 positions, whole-or-nothing limits, server
  restarts, kept error causes, CI-only clangd test.
- [`verona-syntax`](crates/verona-syntax/REVIEW.md): fail-closed shell parsing,
  no evaluation and no deep recursion, parser fuzzing, refused structural
  rewrites, feature builds.
- [`verona-protocol`](crates/verona-protocol/REVIEW.md): version-1
  compatibility, command coverage and generated bindings, model schema
  markers, wire mirrors, connection loop and steering permits, same-user
  socket, error codes.
- [`verona-log`](crates/verona-log/REVIEW.md) covers opt-in, policy changes,
  capabilities and writer access.
- [`verona-log-macros`](crates/verona-log-macros/REVIEW.md) covers literal
  templates, checked requests, numeric slots and hygienic paths.
- [`verona-telemetry`](crates/verona-telemetry/REVIEW.md): content target,
  redacted sinks and escaped forms, export allow-list, spans from commits,
  span names and docs, endpoint check, one global subscriber.
- [`verona-testkit`](crates/verona-testkit/REVIEW.md): no recording in CI,
  cassette scrubbing gaps, secrets out of `Debug`, cassette version, golden
  redaction, finish checks, sources compiled by other crates.
- [`verona-core`](crates/verona-core/REVIEW.md): commit path and replay,
  command idempotency, freeze before dispatch, authorization before
  effects, tool output redaction, mirror conversions, blocking work and
  mutexes, adapter metadata, tool identity, turn completion, layout rules.
- [`verona-cli`](crates/verona-cli/REVIEW.md): host-only and trusted
  settings, one secret list, stdout for frames, `anyhow` and error chains,
  exit codes and JSON status, argument parsing, doctor through library
  parsers, one runtime, Ctrl-C while a command starts.
- [`verona-acp`](crates/verona-acp/REVIEW.md): editor cannot widen a
  session, MCP declarations, fail-closed permissions, responsive reader
  loop, text shown once, wildcard arms and inputs, tool call ids and kinds,
  conformance client.
