# Review notes: verona-tools-patch

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-tools-patch`.

- Every path a patch touches is authorized before anything is written.
  `Patch::plan_paths` lists each source and destination, `Patch::apply` asks
  `allows(given, physical)` for each one, and `PatchTool` allows only a
  spelling whose physical target is the one the host authorized in
  `PatchAccess`. `recheck` compares the target and its bytes again before each
  mutation. A new hunk kind or path goes through all three. The given path is a
  `Path` and the physical one a `Physical`, so the two cannot be swapped.
- `apply_patch` shares the `FileStateTracker` of the file tools: an existing
  file matches its last read, overwriting or deleting a whole file needs a full
  read, and a contextual update keeps the extent of a partial read. A failure
  keeps the changes made before it, as in Codex, and the result lists them
  (`Failure.completed`).
  ([verona-tools-fs glossary](../verona-tools-fs/GLOSSARY.md))
- A message names a workspace path by its display path, as the file tools do:
  a `StaleFile` and a changed file with `Roots::display`, and an `EnvError`
  with `EnvError::describe`, never its own `Display`, which has the absolute
  path (`tests/display_paths.rs`). A message about one path of the patch may
  instead repeat it as the patch spells it (`given` in `src/lib.rs`).
  ([GLOSSARY.md](../../GLOSSARY.md#paths))
- The files adapted from Codex (`parser.rs`, `streaming_parser.rs`,
  `seek_sequence.rs`, `file_update.rs`, `text_file.rs`) keep their
  Apache-2.0 header (`Copyright 2025 OpenAI. Licensed under Apache-2.0.`
  and the "Adapted for Verona" line), `LICENSE-CODEX` and `NOTICE-CODEX`
  stay, and a newly ported file gets the same header. The files keep
  upstream's style, so syncs stay small, and `UPSTREAM.md` names each
  change of behavior from the pinned revision.
  `tests/fixtures/codex-scenarios.json` and `codex-line-cases.json` are
  upstream data and pass without edits; when a change breaks one, stop and say
  so on the issue. ([AGENTS.md](../../AGENTS.md#working-agreement))
- Patch updates and edits use `LineEndingCounts::dominant` from
  `verona_tools_fs::text` for inserted lines (`SourceFile::parse` in
  `src/text_file.rs`). Both decode with `decode_for_edit`, which refuses a
  lossy decode, and word an encoding failure with `encode_refusal`, so both
  refuse in the same words. `TextFormat::encode_verbatim` preserves the
  file's encoding, byte order mark and unchanged line endings.
- `MAX_BYTES` (16 MiB) bounds the patch text and each file, in bytes, and files
  are read with `read_prefix` so a growing file cannot pass it. Messages state
  the limit by formatting `MAX_BYTES` as a `ByteSize`, never as a literal.
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))
- `EditPolicy` is the `[editing]` section. Each epoch stores it
  (`RequestPreamble.editing`) and each invocation its `EditStyle`
  (`FrozenModelConfig`, both in `crates/verona-core/src/prepare.rs`), so
  `patch` and `exact-replace` are stored names. `EditPolicy::select` runs on
  the stored policy for every request, so a change to it, or to its `gpt`
  default, also changes the tools that existing sessions offer. A request that
  replays reasoning keeps the style of the reasoning instead
  (`select_edit_tools` in `crates/verona-core/src/scheduler/edit_tools.rs`).
  `EditStyle::offers` matches tool names as strings (#765).
