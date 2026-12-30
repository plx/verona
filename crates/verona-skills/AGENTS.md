# Agent notes: verona-skills

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns `SKILL.md` parsing, discovery within a root's boundary, the frozen
  catalog `Snapshot`, `load_skill`, `ScopedSkill` and skill grants.
- Register literal native manuals with `StaticManual::parse` in
  `crates/verona-skills/src/snapshot/manual.rs`. Take each section from
  `Package::asset` in the captured inventory. Never execute or expand text.
- Front matter splitting is `verona_types::FrontMatter::split`'s, shared
  with `verona-commands`. Look for no `---` line or byte-order mark here.
- Keep root planning in `crates/verona-cli/src/skills.rs` using
  `SearchPlan::harness_layouts` from `crates/verona-instructions/src/layouts.rs`.
  Preserve the host's root order. The first valid skill of each name wins.

## Rules

- Resolve manual aliases with `ManualReferences` in
  `crates/verona-skills/src/scope.rs`. Keep the `manual` and `name`
  requests separate. A plain manual never requests a grant.
- A skill only requests tools; the host grants them. Ceilings come from host
  settings only, and a `Permit` intersects whole `Rule`s, never tool names.
- Every file discovery or `resolve_resource` returns is canonical, a regular
  file and inside its boundary. Check it with
  `verona_config::boundary::PathBoundary`, which `verona-commands` shares.
- Ask the host's `DiscoveryGate` about every manifest before reading it.
  Only an eligible manifest can take a name or enter the snapshot.
- `Permit`, `Activation` and `Snapshot` are stored: keep their JSON, and the
  `verona_skill_activation` tag that `verona-core` reads them by.
- Look a skill up by a `SkillName` parsed from the caller's text, never by
  the text: parsing normalizes it to NFKC as the manifest's name was.
  Write and read `skill://` paths only with `resource_uri` and
  `parse_resource_uri` (`crates/verona-skills/src/load.rs`).
- Parsing follows the Agent Skills revision pinned in `README.md`.
- The model reads the message of a `ResourceError` and of a
  `ScopedSkillError`. Change a text only to change what the model sees.

## Types

- Skill names are `SkillName` (`crates/verona-skills/src/skill.rs`);
  `Manual.name` in `verona-model` stays a `String`. `skill_grants`
  manifest paths are `verona_types::AbsolutePath`.

## Tests

- `crates/verona-skills/tests/` (discovery, resources, snapshot,
  conformance corpus); grant tests sit in
  `crates/verona-skills/src/grants/tests.rs`.
- `bazel test //crates/verona-skills/...`
- `bazel build --config=lint //crates/verona-skills/...`
- After any parser change, check that
  `//crates/verona-skills:reference_test` passes. It compares the corpus
  with the pinned upstream validator.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).
