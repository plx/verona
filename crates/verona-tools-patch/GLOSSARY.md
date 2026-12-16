# Glossary: verona-tools-patch

Shared terms, including [paths](../../GLOSSARY.md#paths), and the Types
table are in the [root glossary](../../GLOSSARY.md). Much of this crate is
adapted from Codex under Apache-2.0; `crates/verona-tools-patch/UPSTREAM.md`
lists what.

## Terms

- **Patch**: a Codex-format patch, `Patch`
  (`crates/verona-tools-patch/src/lib.rs`), between `*** Begin Patch` and
  `*** End Patch`, at most 16 MiB. The grammar is in the module doc of
  `crates/verona-tools-patch/src/parser.rs`. It is not a unified diff, which
  the editing tools show the client in `FileDiff`
  (`crates/verona-tools/src/result.rs`).
- **Hunk**: one file operation, the private `Hunk`: `*** Add File:`,
  `*** Delete File:` or `*** Update File:`. An update may add
  `*** Move to:` and `@@` chunks of context, removed and added lines.
- **Environment ID line**: an optional `*** Environment ID: <id>` after
  `*** Begin Patch`. `Patch::apply` fails unless it equals the environment's
  `EnvironmentId` (`crates/verona-exec/src/env.rs`).
- **Planned path**: `PlannedPath`, one path the host authorizes before the
  patch runs: the `given` spelling, its resolved `absolute` path, and any
  `removed_ancestor` that an earlier hunk unlinks.
- **Patch access**: `PatchAccess` (`crates/verona-tools-patch/src/tool.rs`),
  the tool's per-call environment handle: the environment and, for each
  given spelling, the physical path the host authorized. A path whose
  physical target is not the authorized one is refused.
- **Change and failure**: a `Change` (`Written` or `Removed`) is one
  completed mutation. A `Failure` lists the changes made before the error;
  they stay, as in Codex.
- **Context match**: `seek_sequence`
  (`crates/verona-tools-patch/src/seek_sequence.rs`) looks for a chunk's
  lines exactly, then ignoring trailing whitespace, then ignoring both ends,
  then with typographic dashes, quotes and spaces read as ASCII. The edit
  tools match `old_string` exactly, apart from line endings.
- **Preferred line ending**: inserted lines take the file's first line
  ending (`SourceFile::parse`, `crates/verona-tools-patch/src/text_file.rs`),
  through a private copy of `LineEnding`. The edit tools take the most
  common ending; {{KEY:line-endings}} makes this crate use
  `verona_tools_fs::text`'s type and policy. Patch also reads only UTF-8,
  where the edit tools decode other encodings too.
- **Edit style**: `EditStyle` (`crates/verona-tools-patch/src/selection.rs`),
  the editing tools a model is offered: `patch` (`apply_patch`) or
  `exact-replace` (`edit`, `multi_edit`). `EditPolicy`, the `[editing]`
  section, picks one per
  [model family](../../GLOSSARY.md#model-id-and-model-family);
  with no matching entry and no `default`, `gpt` models get `patch` and all
  others `exact-replace`.
