# Agent notes: verona-instructions

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns finding, reading and capping `AGENTS.md` and `CLAUDE.md` files,
  their `@` imports, and other harnesses' file layouts (`HarnessHomes`).
- Owns finding the config root (`config_root`). Nothing else but a test makes
  a `verona_types::ConfigRoot`.
- Depends on nothing in the workspace but `verona-types`, and
  `verona-testkit` for its tests, and reads no process environment:
  the caller passes the home and harness directories
  (`HarnessHomes::under`, `with_claude_dir` and `with_codex_dir`).

## Rules

- An import loads only from under its importing file's root, unless
  `external_imports`, which only the host sets, lists the file.
- Report every file or setting you cannot use as a `SkippedFile` with its
  reason, an entry of `external_imports` too. Such an entry allows nothing.
- Discovery walks the working directory's path components and never
  traverses the file system.
- Only a path that does not exist or is no directory has no `.git` entry. Any
  other error stops the search for the root with
  `DiscoverError::GitLookup`, and never leads to a directory further up.
- The cap counts content bytes and cuts the closest files first, on a UTF-8
  boundary, after `FileGate::clean` had the whole text. No import is read past
  the remaining budget.
- A change to what the snapshot digest covers or how it is encoded
  changes `SNAPSHOT_DIGEST_DOMAIN`. The encoding writes each file's digest
  in the `blake3:` form.
- Each load asks its `FileGate` before it opens a file, an import too, and
  before it uses an entry of `external_imports`. It acts on the answer alone.
  Keep the decision out of this crate, and add no way to load without a gate.
- Give the gate each path as it was found, with no link resolved below the
  directory that the host named, and the file that an import comes from.

## Types

- File and snapshot digests are `verona_types::Blake3Digest`, serialized
  with `verona_types::digest::prefixed`.
- An entry of `external_imports` is an `ExternalImport`
  (`crates/verona-instructions/src/imports.rs`): a
  `verona_types::AbsolutePath`, or `~/` and a path. Expand `~` with the home
  directory in `HarnessHomes` alone, for an entry as for an import.

## Tests

- `crates/verona-instructions/tests/load.rs`; unit and property tests sit
  in `crates/verona-instructions/src/`, and proptest keeps failing cases
  in `crates/verona-instructions/proptest-regressions/`. Bazel runs the
  saved cases, but only `cargo test -p verona-instructions` saves a new one.
- `bazel test //crates/verona-instructions/...`
- `bazel build --config=lint //crates/verona-instructions/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
