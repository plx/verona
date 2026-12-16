# Review notes: verona-instructions

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-instructions`.

- An `@` import loads only when its canonical path lies under the
  importing file's root (the project root, or a user file's directory) or
  is listed in `external_imports` (`Reader::visit`, `src/imports.rs`).
  Only the host sets `external_imports`: the CLI takes it from the host
  layers (`instruction_settings`, `crates/verona-cli/src/settings.rs`).
  ([GLOSSARY.md](GLOSSARY.md))
- A file or setting that cannot be used is reported, as discovery and
  imports report a `SkippedFile` with its reason: a cycle, the depth
  limit, the byte budget, a read error. Today `read` drops
  `external_imports` entries that are not absolute or do not canonicalize,
  without a word ({{KEY:config-paths}}).
- Discovery walks the components of the resolved working directory and
  never traverses the file system, so a symlink loop cannot make it spin.
  A looped, dangling or non-regular file is skipped, and two names for one
  file load once (module docs of `src/discover.rs`).
- The cap counts bytes of file content, not headers, and cuts on a UTF-8
  boundary, closest files first. An import is never read past the
  remaining budget (`Reader::bytes`). Every discovered file stays listed
  with its full digest, size and truncation flag.
- The snapshot digest depends only on the cap, the file and skipped
  records and the text. A change to what it covers or how it is encoded
  changes `SNAPSHOT_DIGEST_DOMAIN` (`src/snapshot.rs`).
- The crate reads no process environment: the caller passes the home and
  harness directories (`HarnessHomes::under`). Today
  `HarnessHomes::from_env` reads the home directory, `CLAUDE_CONFIG_DIR`
  and `CODEX_HOME`, and `Reader::visit` reads the home for `~`
  ({{KEY:env-home}}).
- The crate docs describe what production does. Today they say
  `InstructionLoader::load_closest` loads the files for a path touched
  later in a session; only tests call it
  ({{KEY:touched-dir-instructions}}).
