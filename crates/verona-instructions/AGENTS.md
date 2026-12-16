# Agent notes: verona-instructions

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns finding, reading and capping `AGENTS.md` and `CLAUDE.md` files,
  their `@` imports, and other harnesses' file layouts (`HarnessHomes`).
- Depends on nothing in the workspace but `verona-types`, and reads no
  process environment:
  the caller passes the home and harness directories
  (`HarnessHomes::under`). Today `HarnessHomes::from_env` reads the home,
  `CLAUDE_CONFIG_DIR` and `CODEX_HOME`, and `Reader::visit` reads the home
  for `~` (#752).

## Rules

- An import loads only from under its importing file's root, or from a
  directory in `external_imports`, which only the host sets.
- Report every file or setting you cannot use as a `SkippedFile` with its
  reason. Today `imports::read` drops `external_imports` entries that are
  not absolute or do not canonicalize (#770).
- Discovery walks the working directory's path components and never
  traverses the file system.
- The cap counts content bytes and cuts the closest files first, on a UTF-8
  boundary. No import is read past the remaining budget.
- A change to what the snapshot digest covers or how it is encoded
  changes `SNAPSHOT_DIGEST_DOMAIN`. The encoding writes each file's digest
  in the `blake3:` form.
- Docs describe production, which loads once at session start. Today the
  crate docs say `InstructionLoader::load_closest` loads files for paths
  touched later, but only tests call it (#797).

## Types

- File and snapshot digests are `verona_types::Blake3Digest`, serialized
  with `verona_types::digest::prefixed`. `external_imports` is
  `Vec<PathBuf>` until #770 adds `AbsolutePath`.

## Tests

- `crates/verona-instructions/tests/load.rs`; unit and property tests sit
  in `crates/verona-instructions/src/`, and proptest keeps failing cases
  in `crates/verona-instructions/proptest-regressions/`.
- `cargo test -p verona-instructions`
- `cargo clippy -p verona-instructions --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
