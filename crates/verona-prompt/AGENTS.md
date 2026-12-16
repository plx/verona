# Agent notes: verona-prompt

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns harness-authored text: the templates under
  `crates/verona-prompt/templates/`, the `TemplateRegistry`, system prompt
  assembly, notices, and mention and attachment resolution.
- Gathering facts is the caller's: `assemble`
  (`crates/verona-prompt/src/system.rs`) reads no clock, environment, file
  or git.
- HTTP clients follow `verona_provider::http::HttpClient`'s policy. Today
  the attachment client (`crates/verona-prompt/src/attachments.rs`) builds
  its own, with no connect timeout or user agent (#749).
- A file change has one enum. Today `notices::FileChange` duplicates
  `verona_tools_fs::watch::FileChange` (#777).
- A directory attachment marks each entry with
  `verona_tools_fs::list::kind_suffix`, as the list tool does.

## Rules

- Render harness text from a template in the strict environment, so an
  undefined variable is an error. Keep `TemplateRef`'s `blake3:<hex>` text
  byte-identical: the journal records it.
- Keep `SystemBlockKind` order, most stable first, so the cached prefix
  survives.
- State only true facts. Today the CLI passes `EnvironmentFacts::git: None`
  for any git failure, which renders as "not in a git repository" (#740).
- A notice starts with `AUTHORITY_LABEL` and never lands between a tool
  call and its result (`Notice::at_tail`).
- Read a local attachment only through the caller's `Environment`, and on
  replay use the stored `Attachment`. Today a literal path containing `#L`
  and a digit parses as a selection (#734).

## Types

- Template digests are `TemplateDigest`, which wraps the shared digest after
  #760. `Attachment.source_digest` is a hex `String` until #761, and
  selection lines are `usize` until #776.

## Tests

- `crates/verona-prompt/tests/` (attachments, notices, system prompt);
  unit tests sit in `src/`.
- `cargo test -p verona-prompt`
- `cargo clippy -p verona-prompt --all-targets -- -D warnings`
- After a template edit, run
  `VERONA_UPDATE_SNAPSHOTS=1 cargo test -p verona-prompt` to rewrite the
  system prompt snapshots, edit
  `crates/verona-prompt/tests/snapshots/harness_notices.txt` by hand, and
  review the diff.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
