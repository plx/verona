# Agent notes: verona-tools-fs

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the file tools, `FileStateTracker`, text decoding and encoding
  (`crates/verona-tools-fs/src/text.rs`), search rules, `PathVisibility`
  and `FileWatch`. `verona-tools-patch` reuses them, never copies them.
- File I/O goes through the call's `Environment` (`verona-exec`), never
  `std::fs` on a path the model gave. Only `glob`, `list` and `grep` walk
  host files, after `Environment::has_host_files`.
- `FileKind` and its `From<FileType>` impl are `verona-exec`'s, and
  `list::kind_suffix` is the one listing mark for a kind.
- Owns `FileChange` (`crates/verona-tools-fs/src/watch.rs`), which
  `verona-prompt` notices carry. Its snake_case names are model-visible
  text: keep them byte-identical.

## Rules

- Every change to a file passes `FileStateTracker::check_write`, then
  records the write. `apply_patch` shares the tracker: test both crates.
- Refuse to edit a `lossy` decode. Match on a normalized view, splice into
  `Decoded.text` and write with `TextFormat::encode_verbatim` to preserve
  mixed line endings.
- Only `crates/verona-tools-fs/src/visibility.rs` knows that ignore files
  hide paths. A tool calls `PathVisibility::refuse` on each resolved path.
- Use `WalkLimit` (`crates/verona-tools-fs/src/glob.rs`) for glob and list
  result counts and list depth. Accept positive counts that fit `usize` in
  new schemas and enforce the host ceiling when walking.
- A new or renamed tool joins each `verona-core` name list that REVIEW.md
  names, or silently loses that check (#765, #766).
- Model-facing text is stable: the read tool's line prefix and
  `strip_line_numbers` change together, every workspace path is shown with
  `Roots::display`, and a tool description states a limit with
  `ByteSize`'s exact `Display`.
- A walk starts with `PathVisibility::walk`, uses
  `IgnoreOptions::filtered_walk` with `ToolContext::read_filter`, and counts
  the hidden entries. Walks, searches, images and PDFs run in
  `spawn_blocking` and check cancellation. A finished write's diff runs
  there and ignores cancellation (`diff_of_write`).

## Types

- Byte limits are `verona_types::ByteSize`. `LineEnding` here is the one
  line-ending type; the patch tool uses it.
  `FileSnapshot.digest` is a `verona_types::Blake3Digest`, and paths are
  `PathBuf`.
- read's `offset` is a `LineNumber` once `Request::new` checks it. grep's
  `offset` counts results to skip and is not a line number.

## Tests

- Unit tests sit in `src/`. `crates/verona-tools-fs/tests/mounted.rs`
  runs the tools in Docker and microsandbox guests and is ignored.
- `cargo test -p verona-tools-fs`
- `cargo clippy -p verona-tools-fs --all-targets -- -D warnings`
- After an I/O change, with `VERONA_TEST_DOCKER`, `VERONA_TEST_DOCKER_SOCKET`
  and `VERONA_TEST_DOCKER_IMAGE` set, as only CI's Linux job does:
  `cargo test -p verona-tools-fs --test mounted -- --ignored --exact docker`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
