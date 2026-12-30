# Glossary: verona-instructions

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Instruction file**: `AGENTS.md`, and while the `claude` source is on,
  `CLAUDE.md`, `.claude/CLAUDE.md`, `.claude/AGENTS.md` and
  `CLAUDE.local.md` (`CLAUDE_PROJECT_FILES`,
  `crates/verona-instructions/src/layouts.rs`). While the `codex` source is
  on, an `AGENTS.override.md` replaces `AGENTS.md` unless it is blank. One
  that cannot be read still replaces it and is reported as skipped. Both
  sources are on by default (`HarnessSources`).
- **Instruction scope**: `InstructionScope`
  (`crates/verona-instructions/src/discover.rs`), `user` (a user
  configuration directory) or `project` (a directory from the project root
  down). It is not a scope in the spec's sense; see
  [Scope](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Project root**: the explicit root when it contains the working
  directory, else the nearest ancestor with a `.git` entry, else the working
  directory alone (`SearchPlan`,
  `crates/verona-instructions/src/discover.rs`). The CLI gives no other
  explicit root than the [config root](../../GLOSSARY.md#paths), so this is
  the config root. `config_root` in the same file finds that one.
- **Load order and precedence**: user files first, then project
  directories from the outermost in; later text is read as more specific.
  Within one directory, `Precedence`
  (`crates/verona-instructions/src/imports.rs`) puts `CLAUDE.md` last
  (`claude_last`, the default) or `AGENTS.md` last (`agents_last`).
- **Import**: an `@path` reference outside code in a `CLAUDE.md` or
  `CLAUDE.local.md`, followed up to `MAX_IMPORT_DEPTH` (4) hops
  (`crates/verona-instructions/src/imports.rs`). An imported file must lie
  under the project root, or for a user file under that file's directory,
  unless `external_imports` lists it, and pass the file gate.
- **External import**: `ExternalImport`
  (`crates/verona-instructions/src/imports.rs`), an entry of
  `instructions.external_imports`: an absolute path, or `~/` and a path from
  the home directory. `InstructionLoader::external_imports` returns the files
  that the entries name, with `~` expanded. An entry that allows nothing is
  reported as a skipped file.
- **Cap**: the limit on file content in the snapshot text,
  `DEFAULT_CAP_BYTES` (32 KiB) unless set, in bytes; headers do not count
  (`crates/verona-instructions/src/snapshot.rs`). The closest files are cut
  first, and `Truncation` records what was cut.
- **Instruction snapshot**: `InstructionSnapshot`
  (`crates/verona-instructions/src/snapshot.rs`), the record of which files
  were loaded or skipped and the text they produced. It is not a file
  checkpoint. Each file's `digest` and the snapshot's `digest` are
  `Blake3Digest`s, serialized as `blake3:` followed by 64 lowercase hex
  digits.
- **Provenance header**: `<!-- source: PATH (SCOPE) -->`, written before
  each file's text in `InstructionSnapshot.text`. A file the cap cut is
  followed by `<!-- truncated: included N of M bytes -->`.
- **Harness layout**: where another agent harness keeps its files; here
  "harness" never means Verona. `Harness` is `claude`, `codex` or `agents`,
  `HarnessSources` turns each on, `HarnessHomes` locates their user
  directories, and `LayoutKind` is `instruction`, `skill_directory` or
  `mcp_config` (`crates/verona-instructions/src/layouts.rs`).
- **Instruction load**: `InstructionLoad`
  (`crates/verona-instructions/src/snapshot.rs`), the record of one load: the
  project root, the closest directory with something new, the names followed
  and the instruction snapshot. A session has one from its start
  (`load_at_start`) and one for each later load (`load_reached`), which
  `verona-core` makes when a file tool reaches a directory
  (`crates/verona-core/src/scheduler/instructions.rs`).
- **File gate**: `FileGate` (`crates/verona-instructions/src/snapshot.rs`),
  which decides about each file before a load opens it, and about each
  external import, with a `Verdict`. It takes known credentials out of the text
  of a file. The gate of a session is `Access`
  (`crates/verona-core/src/scheduler/instructions.rs`).
