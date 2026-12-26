# Review notes: verona-tools-fs

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-tools-fs`.

- Every change to a file passes `FileStateTracker::check_write` and then
  records the write. Replacing a whole file needs a `ReadRange::Full` record,
  an exact edit needs any record, and a `DocumentView` (PDF pages, notebook
  cells) never counts as a full read. Records are keyed by the
  `ResolvedPath` that `Environment::resolve` returns. `apply_patch` shares the
  tracker, so a change to these rules changes `verona-tools-patch` too.
  ([GLOSSARY.md](GLOSSARY.md))
- File access goes through the call's `Environment` (`resolve`, `metadata`,
  `read`, `write_atomic`), never `std::fs` on a path the model gave. Only glob,
  list and grep walk host files, after `Environment::has_host_files` and after
  resolving their start inside the roots. A change to this I/O passes the
  Docker test that only CI's Linux job runs:
  `cargo test -p verona-tools-fs --test mounted -- --ignored --exact docker`.
- Every tool that takes a path refuses one the model may not see with
  `PathVisibility::refuse` (`src/visibility.rs`), which checks each name the path
  has on the way. A tool that walks a tree makes that check for the start with
  `PathVisibility::walk`, then builds its walker with
  `IgnoreOptions::filtered_walk` and the call's `ToolContext::read_filter`. No
  tool reads an ignore file or names one by itself.
- Nothing passes over an ignore file that is there and cannot be read, as the
  `ignore` crate does. A call that needs the file is refused. A walk that comes
  to one further down leaves out everything in that directory and says so. The
  text names the file, never a pattern in it or a file in a hidden directory
  (`an_unreadable_ignore_file_refuses_what_it_could_hide` and
  `a_refusal_names_no_unreadable_file_in_a_hidden_directory`,
  `src/visibility.rs`).
- A result names each `.gitignore`, `.ignore` or `info/exclude` that the walk
  could not open, since the `ignore` crate goes on without its patterns and does
  not report it. It gives only the kind of the error, and is silent about a file
  that the model may not see under each of its names
  (`a_result_names_a_file_with_search_rules_that_cannot_be_opened` and
  `a_result_names_no_unread_file_that_the_model_may_not_see`,
  `src/ignore.rs`).
- A walk opens no ignore file that is not a regular file, `.gitignore`,
  `.ignore` and Git's `info/exclude` included, because a named pipe would block
  it. These three may be a directory or `/dev/null`, which cannot block and
  count as empty. The `ignore` crate opens them without a look, so a new option or version
  of the crate that reads another file adds it to `IgnoreOptions::files_in`
  (`a_walk_opens_no_pipe_in_the_place_of_an_ignore_file`, `src/ignore.rs`).
  A walk and the check of its start go through `unless_cancelled`
  (`src/glob.rs`), so an interrupt ends the call when one of them blocks.
- No spelling that leads to a hidden file gets past the filter: another case,
  another Unicode composition or a link that spells the workspace in another
  case. `IgnorePatterns` (`crates/verona-config/src/ignore_patterns.rs`) is the
  one place that joins spellings, and folds a pattern and the path it is
  matched with in the same way. `src/visibility/spelling.rs` gives the filter
  the name on the disk
  (`a_file_system_that_ignores_case_gives_no_way_around_the_filter`,
  `src/visibility.rs`, which does its work only on a disk that ignores case).
- A listing's count of hidden entries depends only on the directories it went
  into. A count that changed with the pattern, a filter or the search text
  would let the model guess a hidden name
  (`the_count_of_hidden_entries_says_nothing_about_their_names`,
  `src/glob.rs`).
- `verona-core` picks behavior by tool name: the read-rule filter for `read`,
  `view_image`, `list`, `glob` and `grep` (`authorize`), path arguments
  (`tool_info`), the after-edit check (`changed_file`, `checks.rs`) and the
  file watch (`scheduler/file_changes.rs`). A new or renamed tool here goes
  into each list that applies to it, or it silently loses that check. `read`,
  `view_image`, `glob`, `list` and `grep` declare `ToolMeta::read_only()`, so
  they run without approval and in plan mode. (#765, #766)
- A tool that reads a path has a `Tool::missing_path_text` and answers with the
  same text for a missing path. Without it, the refusal of a path below a
  protected file shows that the file is there.
- Edits keep bytes nobody edited. They match on a normalized view and splice
  into `Decoded.text` (`src/edit.rs`). Edits and patch updates refuse a
  `lossy` decode, use `LineEndingCounts::dominant` for new line breaks and
  write with `TextFormat::encode_verbatim` to preserve the encoding, byte
  order mark and unchanged line endings.
- Model-facing text is stable. The read tool's line prefix
  (`{number:>width$}\t` in `src/read.rs`) and `strip_line_numbers`
  (`src/edit.rs`) change together. Results come in path order so that paging is
  stable, a cut ends with a notice saying how to get the rest, and a limit is
  reported in the unit it is enforced in. A byte limit is written with
  `ByteSize`'s exact `Display`, formatted from the value it enforces; only
  a measured size, such as a file's length in `FileTooLarge`, uses
  `ByteSize::approximate`. Every tool shows a workspace path with
  `Roots::display`, an `EnvError` with `EnvError::describe` and a walk's
  error with `walk_error` (`src/glob.rs`), never with their own `Display`,
  which has the absolute path. A message about the `path` argument itself may
  repeat it as the model wrote it, as `shown` in `src/read.rs` does. The
  structured `path` of `read` and `view_image` stays absolute.
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines),
  [GLOSSARY.md](../../GLOSSARY.md#paths))
- Walks, searches and image and PDF work run in `spawn_blocking`, and each walk
  checks cancellation as it goes. `unified_diff` can take up to its 1 s
  timeout, so write and edit run it there through `diff_of_write`
  (`src/write.rs`). A cancelled call waits for that diff, because it must still
  report the change it made.
