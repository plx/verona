# Review notes: verona-instructions

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-instructions`.

- An `@` import loads only when its canonical path lies under the
  importing file's root (the project root, or a user file's directory) or
  is listed in `external_imports` (`Reader::visit`, `src/imports.rs`).
  Only the host sets `external_imports`: the CLI takes it from the host
  layers (`instruction_settings`, `crates/verona-cli/src/settings.rs`).
  `ExternalImport` refuses an entry that is neither absolute nor `~/` and a
  path, so a bad one is an error of the settings and never a silent loss.
  ([GLOSSARY.md](GLOSSARY.md))
- A file or setting that cannot be used is reported, as discovery and imports
  report a `SkippedFile` with its reason: a cycle, the depth limit, the byte
  budget, a read error, and an entry of `external_imports` that allows nothing.
  That is one that cannot be resolved, one that leads to a directory, one with
  `~/` without a home directory, and one that the gate refuses
  (`FileGate::entry_verdict`). It is no error of the settings, because a file
  can be missing on one of several machines (#1428).
- Discovery walks the components of the resolved working directory and
  never traverses the file system, so a symlink loop cannot make it spin.
  A looped, dangling or non-regular file is skipped, and two names for one
  file load once (module docs of `src/discover.rs`).
- The cap counts bytes of file content, not headers, and cuts on a UTF-8
  boundary, closest files first. It cuts what `FileGate::clean` returned for
  the whole text, so that no part of a credential is left. An import is never
  read past the remaining budget (`Reader::bytes`). Every discovered file stays
  listed with its full digest, size and truncation flag.
- The snapshot digest depends only on the cap, the file and skipped
  records and the text. A change to what it covers or how it is encoded
  changes `SNAPSHOT_DIGEST_DOMAIN` (`src/snapshot.rs`).
- The crate reads no process environment: the caller passes the home and
  harness directories (`HarnessHomes::under`, `with_claude_dir` and
  `with_codex_dir`).
- `InstructionLoader::load_at_start` and `load_reached` ask their `FileGate`
  before they open each file, a discovered one or an import (`Reader::visit`,
  `src/imports.rs`), and before they look whether an override is blank
  (`agents_name`, `src/discover.rs`). A file that the gate skips is reported,
  its imports are not followed, and its name does not stand for text that came
  in by another one. No public function reads a file without a gate (#1385).
- The gate can only judge what it is told. A `Candidate` keeps the links in its
  path, also those of a user directory, and names the file that imports it.
- A session loads nothing twice. What it has is known by the names and files
  of its earlier `InstructionLoad`s, taken below the current project root. The
  name of a skipped file is not among them, so the file is tried again. A
  change to the record still reads the ones in journals.
