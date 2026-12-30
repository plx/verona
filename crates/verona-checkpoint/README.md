# File checkpoints

Library hosts can snapshot a working directory and explicitly restore its
files. A context rewind never invokes file restoration. The API requires
Git on `PATH` and an existing, private data directory for this project,
outside the workspace. Keep this directory private because it contains
the full contents of captured files, including uncommitted edits, and
the names of excluded paths.

If the host, or the program that starts it, can ignore `SIGCHLD`, the host
[handles that signal](../../docs/platforms.md#platform-dependent-behavior)
first. Otherwise Git runs, but its exit status can be lost, and then the call
fails.

On macOS, Verona uses `/usr/bin/env` to find Git on the supplied `PATH`.
If a checkpoint or worktree command fails, the error includes its exit
status even when the command produced no diagnostic text.

For a Verona session, [record the checkpoint in the journal](../../docs/workspace-references.md#using-a-session)
so a later rewind can explain drift and an explicit restore has a durable
outcome. The lower-level API below manages file trees alone.

```rust
use std::path::Path;
use verona_checkpoint::snapshot::{CheckpointError, CheckpointStore, GitCheckpoints};

fn capture(root: &Path, project_data: &Path) -> Result<(), CheckpointError> {
    let store = GitCheckpoints::open(root, project_data)?;
    let before = store.snapshot()?;
    // Run the intended edits here.
    let after = store.snapshot()?;
    let paths = store.changed_paths(&before, &after)?;
    println!("{} covered paths changed", paths.len());
    Ok(())
}
```

Save the entire `Snapshot`, including `skipped` and `exclusions`. Its
JSON form keeps each skipped name exactly. A name that is not UTF-8 is
written as `{"bytes":"<hex>"}` instead of a string. Each name is a
`CheckpointPath`: a relative path of plain names with no `.git`
component. Reading a `Snapshot` that names any other path fails, so a
restore never reaches outside the workspace or into its Git directory.
`tree` and `exclusions` are `GitOid`s, full Git object ids that JSON
holds as lowercase hexadecimal. The `tree` identifies raw
file bytes, executable bits and symbolic links in `file-checkpoints.git`
under the project data directory. Each capture uses a temporary index.
It creates no commits or branches and leaves the working repository's
index and object database alone. Captures work in a checkout, a linked
worktree or a plain directory. Supply the root of the checkout to use
its tracked paths and repository-specific ignore rules.

## What gets captured

1. A matching rule in an ignore file, `.veronaignore` by default, excludes the
   file, even when tracked.
2. A matching `.worktreeinclude` rule includes an otherwise ignored file.
3. Other files follow Git's standard ignore rules.

Put the first two files at the workspace root. Both use Git ignore pattern
syntax. For example, include `build/` in `.worktreeinclude` and exclude
`build/cache/` in `.veronaignore`. Checkpoints read only these root files.

The two files treat a `!` pattern for something in a directory differently. In
an ignore file, an excluded directory excludes everything in it, whatever a `!`
pattern says, as it does [for the file tools](../../docs/configuration.md#ignore-files).
With `secrets/` and `!*.md`, `secrets/notes.md` is left out. In
`.worktreeinclude`, the pattern for the deepest name decides: `build/` and
`!build/cache/` include `build` without its cache. A pattern for directories,
such as `*/`, never matches the workspace root in either file.

An ignore file has
[two readings of braces](../../docs/configuration.md#ignore-files), and a file is
left out when either one excludes it. `{a,b}.env` leaves out `a.env` and `b.env`,
and also a file with the name `{a,b}.env`. In `.worktreeinclude`, `{a,b}.env`
includes only `a.env` and `b.env`, and `\{a,b\}.env` the file with the braces.

The patterns in an ignore file ignore letter case
[where those of the file tools do](../../docs/configuration.md#ignore-files):
on macOS and Windows, and in a workspace on a disk that ignores case. So
`Secrets/` also leaves out `secrets/`. `store.case_insensitive(yes)` changes
the default. For `.worktreeinclude`, case counts on every system. For
`.gitignore`, Git decides with its `core.ignoreCase` setting.

The `.veronaignore` files also
[hide paths from the model](../../docs/user-guide.md#keep-the-agent-away-from-files),
and there they apply in subdirectories and above the workspace too. A
checkpoint's coverage decides what a later restore leaves alone, so it comes
from the checkout alone. A file that only a nested `.veronaignore` excludes is
still captured.

To keep other files out of checkpoints than out of the model's sight, pass the
names of the ignore files to `store.with_ignore_files(names)`. A file is left
out when any one of them excludes it, and an empty list excludes nothing. The
[`checkpoints.ignore_files` setting](../../docs/configuration.md#ignore-files)
is for this, and `verona_config::ignore_files::checkpoints(&config)` reads it.
The names can change between a capture and its restore. A restore stops before
any change when a captured file is on the disk and excluded now, with
[one exception](#restoring-files).

Set `store.with_untracked_limit(bytes)` to change the default 10,000,000-byte
limit for each untracked file. Larger untracked files appear in `skipped`.
Compare those paths separately when reporting the coverage of a tree diff.
Restoration uses the exact names, even those that are not UTF-8. Drift
notices show such names with replacement characters.
Empty directories, nested checkouts and Git metadata stay outside the tree.
Each snapshot also records the names of excluded files in a private blob.
The `exclusions` field identifies this blob. It can differ between snapshots
of the same tree and has no effect on the list of changes.

## Restoring files

After explicit authorization, call `store.restore(&before)?` with exclusive
access to the workspace. This replaces captured files and removes covered
additions. It leaves skipped files alone and preserves files excluded
at capture or restore time, even after the index or ignore rules change.
On Unix, rewriting an executable preserves its ordinary permission bits.
Recreating a missing executable uses `0755` narrowed by the process umask.
A missing object or an excluded file in
the way stops restoration before edits begin. A later filesystem error can
leave a multi-file restore partially applied. Capture while writers are idle
to obtain a consistent view across files.

On a disk that ignores case, such as the default on macOS, two spellings of a
name are one file. After `git mv readme.md README.md`, a restore gives that
file its captured content and then renames it to `readme.md`. It never removes
the file first, so a failure in between leaves it under one of the two names.
It does the same for directories. Three things follow:

- A skipped or excluded file stays, also if its name now has another case.
- The restore leaves a name alone that Git still spells as the checkpoint
  does. When a tracked file is renamed without `git mv`, Git keeps the old
  spelling in its index, so a checkpoint does not know the name on the disk.
- Some disks do not rename a file when only the case changes. The file then
  keeps its new name and has the captured content.

On a disk that keeps case apart, two such names are two files.

Checkpoints from earlier versions can hold files that are excluded now, for three
reasons:

- Case counted on every system. On macOS and Windows, such a checkpoint can
  hold `secrets/key` although `Secrets/` is in `.veronaignore`.
- A `!` pattern brought a file back from an excluded directory. Such a
  checkpoint can hold `secrets/notes.md` although `.veronaignore` has `secrets/`
  and `!*.md`.
- Braces had one reading. Such a checkpoint can hold a file with the name
  `secret{1}.txt` although that is in `.veronaignore`, or `a.md` although the
  patterns are `*.md` and `!{a,b}.md`.

Such a checkpoint still restores. A file that one of these versions would have
captured stays as it is: `restore` neither replaces nor recreates it, and
restores all the others. It does the same if you add the patterns after the
capture. A list of changes since such a checkpoint names the file, because only
one of the two trees has it. The list is for a person. The
[notice for the model](../../docs/workspace-references.md#using-a-session)
leaves the file out.

With a pattern such as `*/` in an ignore file, earlier versions left out the
files at the workspace root. `restore` leaves alone those that were there at the
capture. It removes those added since, as it does for any checkpoint.

With a pattern such as `*/` in `.worktreeinclude`, earlier versions also
captured the files at the workspace root that Git ignores. A checkpoint that
holds such a file still restores it.

See [workspace references in the data model](../../docs/spec/data-model.md#87-what-these-operations-do-not-roll-back).

## Parallel sessions in Git worktrees

To request a separate checkout for a new session, call
`verona_checkpoint::worktree::create_session(&store, checkout, id, start)?`
with a `ProjectStore`, a path in the source checkout, a fresh `SessionId`
and the usual `SessionStart`. Git creates a detached worktree at the
current commit under `session-worktrees/<session-id>` in the project's
private data directory. Staged changes, unstaged edits and untracked files
stay with the original checkout. The worktrees share Git objects and refs.

Use the returned `state.session.working_directory()` as the root for tools
and execution. Loading the session again returns the recorded absolute
path. A missing checkout requires explicit attention. Never silently
substitute the source directory.

To remove a worktree, stop all writers and preserve your changes first.
Call `verona_checkpoint::worktree::remove(&store, id)?` explicitly. This
requires an idle session, its original detached commit and a clean checkout
including ignored and untracked files. A worktree with commits or edits
to keep can be managed separately with Git. Cleanup leaves the session's
recorded path in the journal for historical use.
