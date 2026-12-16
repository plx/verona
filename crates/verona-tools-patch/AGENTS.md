# Agent notes: verona-tools-patch

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns Codex-format patches (`Patch`,
  `crates/verona-tools-patch/src/lib.rs`), the `apply_patch` tool
  (`PatchTool`) and the edit-tool choice (`EditPolicy`, `EditStyle`,
  `crates/verona-tools-patch/src/selection.rs`).
- Reuses `verona-tools-fs` for read records and text handling. Today
  `SourceFile::parse` (`crates/verona-tools-patch/src/text_file.rs`) keeps
  a private `LineEnding` and takes the file's first line ending, not
  `LineEndingCounts::dominant` (#746).
- The crate is Apache-2.0 only (`license` in its `Cargo.toml`), because
  most of `src/` is adapted from Codex.

## Rules

- The Codex-derived files in `crates/verona-tools-patch/src/`
  (`parser.rs`, `streaming_parser.rs`, `seek_sequence.rs`,
  `file_update.rs`, `text_file.rs`) keep their two-line Apache-2.0 header
  and upstream's style. A newly ported file gets the header, and
  [UPSTREAM.md](UPSTREAM.md) records each change of behavior.
- Never edit the upstream fixtures in
  `crates/verona-tools-patch/tests/fixtures/`. If a change breaks one, stop
  and say so on the issue.
- Authorize every path from `Patch::plan_paths` before the first write, and
  `recheck` before each mutation. A failed hunk keeps earlier changes and
  lists them in `Failure.completed`, as Codex does.
- Never touch a path the agent ignore file covers. Today patch does not
  check it (#745).
- `MAX_BYTES` bounds the patch and each file, read with `read_prefix`.
  Messages state it as `ByteSize::from_len(MAX_BYTES)`, never a literal.
- `EditStyle` names and `EditPolicy` are stored in every epoch, so a change
  to `EditPolicy::select` or its `gpt` default changes reopened sessions.
  Today `EditStyle::offers` matches tool names as strings (#765).

## Types

- Line endings are `verona_tools_fs::text::LineEnding` (#746). The paths
  `Patch::apply` passes to `allows(given, physical)` are `PathBuf`s told
  apart only by position until #771.

## Tests

- `crates/verona-tools-patch/tests/scenarios.rs` replays both upstream
  fixtures; the upstream parser and matcher cases sit in `src/`.
- `cargo test -p verona-tools-patch`
- `cargo clippy -p verona-tools-patch --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
