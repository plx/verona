# File checkpoints

Library hosts can snapshot a working directory and explicitly restore its
files. A context rewind never invokes file restoration. The API requires
Git on `PATH` and an existing, private data directory for this project,
outside the workspace. Keep this directory private because it contains
the full contents of captured files, including uncommitted edits, and
the names of excluded paths.

For a Verona session, [record the checkpoint in the journal](../../docs/workspace-references.md#using-a-session)
so a later rewind can explain drift and an explicit restore has a durable
outcome. The lower-level API below manages file trees alone.

```rust
use std::path::Path;
use verona_checkpoint::snapshot::{CheckpointStore, GitCheckpoints};

fn capture(root: &Path, project_data: &Path) -> anyhow::Result<()> {
    let store = GitCheckpoints::open(root, project_data)?;
    let before = store.snapshot()?;
    // Run the intended edits here.
    let after = store.snapshot()?;
    let paths = store.changed_paths(&before, &after)?;
    println!("{} covered paths changed", paths.len());
    Ok(())
}
```

Save the entire `Snapshot`, including `skipped` and `exclusions`. Its `tree` identifies raw
file bytes, executable bits and symbolic links in `file-checkpoints.git`
under the project data directory. Each capture uses a temporary index.
It creates no commits or branches and leaves the working repository's
index and object database alone. Captures work in a checkout, a linked
worktree or a plain directory. Supply the root of the checkout to use
its tracked paths and repository-specific ignore rules.

## What gets captured

1. A matching `.veronaignore` rule excludes the file, even when tracked.
2. A matching `.worktreeinclude` rule includes an otherwise ignored file.
3. Other files follow Git's standard ignore rules.

Put the first two files at the workspace root. Both use Git ignore pattern
syntax. For example, include `build/` in `.worktreeinclude` and exclude
`build/cache/` in `.veronaignore`. Set
`store.with_untracked_limit(bytes)` to change the default 10,000,000-byte
limit for each untracked file. Larger untracked files appear in `skipped`.
Compare those paths separately when reporting the coverage of a tree diff.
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

See [workspace references in the data model](../../docs/spec/data-model.md#87-what-these-operations-do-not-roll-back).
