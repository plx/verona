# Glossary: verona-tools-fs

Shared terms, including [paths](../../GLOSSARY.md#paths), display paths and
[byte, character and line counts](../../GLOSSARY.md#bytes-characters-and-lines),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **File state tracker**: `FileStateTracker`
  (`crates/verona-tools-fs/src/state.rs`), one per session, shared by the
  file tools, `apply_patch` and `FileWatch`. Per resolved path it keeps a
  `ReadRecord`: the `FileSnapshot` seen, the `ReadRange` returned, and
  whether a read or a write produced it (`RecordOrigin`).
- **Read before write**: `FileStateTracker::check_write` refuses to change a
  file the agent has not read, or that changed since (`StaleFile`).
  Replacing a whole file needs a whole-file record; a
  `ReadRange::DocumentView` (PDF pages, notebook cells) or
  `ReadRange::MatchWindows` (literal hits and context) is partial.
- **Matching window** (`crates/verona-tools-fs/src/read/matches.rs`)
  is a contiguous selection around one or more hit lines. The scan covers a
  prefix of one snapshot. A view may show fewer windows than the scan found.
- **File snapshot**: `FileSnapshot`, a file's modification time, length and
  [content digest](../../GLOSSARY.md#digests) as a tool saw it. It is not a file checkpoint; see
  [snapshot](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Text format**: `TextFormat` (`crates/verona-tools-fs/src/text.rs`), the
  encoding, byte order mark and preferred `LineEnding` that `decode` found.
  `TextFormat::encode` converts all line endings to that style.
  `TextFormat::encode_verbatim` keeps each ending as supplied.
- **Dominant line ending**: `LineEndingCounts::dominant`, the most common
  style. Ties favor `\n`, then `\r\n`. Edits and `apply_patch`
  (`crates/verona-tools-patch/src/text_file.rs`) use it for new line breaks.
- **Binary**: what `classify` (`crates/verona-tools-fs/src/detect.rs`) calls
  a file whose first `SNIFF_LEN` (8 KiB) bytes hold a zero byte outside
  UTF-16, many control characters, or a PDF header. `FileLimits` caps a
  file read whole, 16 MiB by default.
- **Not editable**: `NotEditable` (`crates/verona-tools-fs/src/text.rs`),
  why `decode_for_edit` refuses a file: it is binary, in an unsupported
  encoding, or would not be written back byte for byte. Its message is what
  edit, multi_edit and `apply_patch` tell the model.
- **Ignored and excluded**: an ignored path matches the search rules,
  `IgnoreOptions` (`crates/verona-tools-fs/src/ignore.rs`): `.gitignore`,
  `.ignore`, hidden files and VCS directories. Walks skip it, but a tool may
  still read it by name. An excluded path is one the model may not
  [see](../../GLOSSARY.md#paths), because an agent ignore file such as
  `.veronaignore` matches it. Walks leave it out and count it, and every file
  tool and `apply_patch` refuse it with `PathVisibility::refuse`
  (`crates/verona-tools-fs/src/visibility.rs`), in an environment with host
  files. `AgentExclusion` says which name of the path is excluded.
- **Unreadable ignore file**: an agent ignore file that is there and cannot
  be read as a whole: one without read permission, a directory in its place, a
  link that leads to no file, or a file with a line that is not UTF-8 or not a
  valid pattern. It might hide anything in its directory and below, so a path
  there is refused as `AgentExclusion::UnreadableFile`, and a walk that comes
  to one leaves out that directory's contents.
- **Near match**: `NearMatch` (`crates/verona-tools-fs/src/edit.rs`), why an
  `old_string` matched nowhere: it carries the read tool's line-number
  prefixes, or differs only in indentation and trailing whitespace.
- **Structural pattern**: a Rust or Python code pattern, with captures such
  as `$VALUE` (one node) and `$$$ARGS` (a sequence), that grep and a single
  edit accept instead of text. Its language is the private `Dialect`
  (`crates/verona-tools-fs/src/structural.rs`).
- **File watch**: `FileWatch` (`crates/verona-tools-fs/src/watch.rs`)
  reports a `FileChange` (`Created`, `Modified`, `Removed`) to a file the
  session has read, and a `verona-prompt` notice tells the model. Native notifications are only hints; it compares the
  file with the tracker's record.
