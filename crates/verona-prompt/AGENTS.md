# Agent notes: verona-prompt

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns harness-authored text: the templates under
  `crates/verona-prompt/templates/`, the `TemplateRegistry`, system prompt
  assembly, notices, and mention and attachment resolution.
- Gathering facts is the caller's: `assemble`
  (`crates/verona-prompt/src/system.rs`) reads no clock, environment, file
  or git.
- HTTP clients follow `verona_provider::http::HttpClient`'s policy. The
  attachment client (`crates/verona-prompt/src/attachments.rs`) chooses only
  its redirect check and per-request timeout.
- A notice's file change is `verona_tools_fs::watch::FileChange`. Define
  no other.
- A directory attachment marks each entry with
  `verona_tools_fs::list::kind_suffix`, as the list tool does.

## Rules

- Render harness text from a template in the strict environment, so an
  undefined variable is an error. Keep `TemplateRef`'s `blake3:<hex>` text
  byte-identical: the journal records it.
- Use `ProfileTemplate::register` in
  `crates/verona-prompt/src/registry/profile.rs` for native commands and
  views. The host chooses `RenderProfile`, binds the revision and checks
  the context schema. Keep manuals literal. Meter new filters before
  allocation and omit source text, context values and output from errors.
- Keep `SystemBlockKind` order, most stable first, so the cached prefix
  survives.
- Render all three `GitFacts` cases in `crates/verona-prompt/src/system.rs`.
  Say "not in a git repository" only for `NoRepository`.
- A notice starts with `AUTHORITY_LABEL` and never lands between a tool
  call and its result (`Notice::at_tail`).
- Read a local attachment only through the caller's `Environment`, and on
  replay use the stored `Attachment`.

## Types

- Use `TemplateId` for registered templates and recorded references.
  Keep names from a MiniJinja lookup as text until a registry entry matches.
- Template digests are `TemplateDigest`, which wraps
  `verona_types::Blake3Digest`; convert with `as_digest` and `From`.
  `Attachment.source_digest` is an optional `Blake3Digest` of the complete
  source bytes. A selection holds a `LineRange` (`verona-types`).

## Tests

- `crates/verona-prompt/tests/` (attachments, notices, system prompt);
  unit tests sit in `src/`.
- `bazel test //crates/verona-prompt/...`
- `bazel build --config=lint //crates/verona-prompt/...`
- After a template edit, run
  `VERONA_UPDATE_SNAPSHOTS=1 bazel run //crates/verona-prompt:system_prompt_test` to rewrite the
  system prompt snapshots, edit
  `crates/verona-prompt/tests/snapshots/harness_notices.txt` by hand, and
  review the diff.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
