# Workspace references on rewind

A context rewind leaves files where they are. Library hosts can record a
workspace reference with a named cut, rewind the context with a drift
notice and, independently, restore files after explicit authorization.

## Using a session

Open a [file checkpoint store](../crates/verona-checkpoint/README.md) for
this session's workspace and its private project data directory. Use one
`verona_core::checkpoints::Checkpoints` instance for each live workspace
and session. Start with a fresh instance after reopening a session.

```rust
let files = verona_checkpoint::snapshot::GitCheckpoints::open(root, project_data)?;
let mut host = verona_core::checkpoints::Checkpoints::new(files);
let cut = host.checkpoint(&mut session, Some("Before edits".into()))?;
let id = cut.checkpoint.id;
```

The host records the current legal cut in a `workspace.ref_recorded`
event. Retrieve it with `session.state().workspace.checkpoint(id)` or
list all cuts with `session.state().workspace.checkpoints()`.
Recording the cut still succeeds if the file capture fails. The resulting
checkpoint has no workspace reference. The host logs one warning per failed
capture, with `operation` set to `capture`. Check the `failure` field.

- `Io` includes the I/O error kind. Check access to the workspace and
  checkpoint database.
- `ObjectStore` means the host could not store the workspace evidence.
- `Encoding` indicates a JSON failure while capturing the workspace.
- `Snapshot` covers other backend failures. Check the file selection rules
  and private Git database. For example, a directory named
  `.veronaignore` prevents capture.

The warning omits paths and error text even with private logging enabled.
Replaying the journal does not repeat it.

A rewind notice lists the changed paths and the skipped ones. If the host
cannot read a list, the notice leaves those paths out and does not say why.
The host logs one warning, with `operation` set to `compare` and the same
`failure` values. `ObjectStore` then means the host could not read the
workspace evidence.

The host reuses an observation until a journaled operation could have
changed files. Call `host.files_may_have_changed()` after edits outside
the journal, including interrupted writes. Capture with writers idle to
obtain a consistent tree.

For an accepted rewind proposal, supply a normal
`verona_model::rewind::Rewind` command with the current expected head,
`checkpoint = Some(id)` and `after = cut.checkpoint.after`. Call
`host.rewind(&mut session, command)?`. The host stores any drift notice
before protocol validation, then appends the observation and context
transition together. Workspace path names are untrusted evidence.

Only after the user authorizes replacing files, obtain exclusive access
to the workspace and call `host.restore(&mut session, id)?`. It returns
an operation ID. The journal records the request and start before edits,
then the success or failure. Look up the result in
`session.state().operations.get(operation_id)`. Restoring files leaves
the selected context unchanged. A successful one can
[leave alone](../crates/verona-checkpoint/README.md#restoring-files) a captured
file that an ignore file excludes now. A failed restore can leave some files
changed. `CheckpointsError::Restore` has the reason as its `source()`,
which can name private paths, so the journal records only a code.
`CheckpointsError::CaptureUnavailable` means that the checkpoint has no
workspace reference to restore. If the host reports
`CheckpointsError::Unsettled`, inspect the workspace and reconcile the
outstanding operation before deciding whether to retry. If restoring the
files failed too, its `restore` field has that error and its message shows
the reason, which can name private paths.
Recovery never reruns the restore.

Session bundles retain references, descriptors, skipped paths and notice
content. The private Git trees and exclusion data stay in the project
database. Reopening an imported session can reconstruct its history
without that database. Restoring its files requires the original objects.

## Providing a different workspace backend

The `verona_model::workspace` module does no filesystem I/O. The host
supplies a `Workspace` implementation for capture, path comparisons and
skipped-file lists.

Keep a `Tracker` for each live session and workspace. Call
`files_may_have_changed()` after an operation that could have edited files,
even if the operation failed or was interrupted. The next `observe` at an
attempt boundary or `checkpoint` at a named cut takes a fresh reference.
Otherwise the tracker reuses the earlier observation and its source event.
Start with a fresh tracker after a restart if changes may have gone
unobserved.

A `WorkspaceCheckpoint` pairs the original context checkpoint with an
optional `WorkspaceRef`. Keep the kind, opaque tree identity, observation
ID and event together. When the store skips large files, record their
paths in the immutable object named by `skipped_ref`. A capture failure
leaves the reference absent. The journal omits the cause.
`verona_checkpoint::journal::Evidence::capture_error()` exposes the full
error to the host. `Evidence::paths_error()` does the same for the first
path comparison or skipped-file list that failed. Log only a failure category.

## Preparing a rewind

Pass the chosen cut, the host's current reference and the accepted rewind
proposal to `WorkspaceCheckpoint::rewind`. Equal tree identities of the same
kind require no comparison. If the identities differ, the notice reports
the changed paths when available. If a reference is missing or incomparable,
the notice says drift is unknown. Skipped paths are outside the comparison.

If the validator reads content objects, use
`WorkspaceCheckpoint::prepare_rewind`, store the returned notice bytes
as a JSON content object, then validate the resulting command with
`verona_model::rewind::rewind`. Otherwise store the `notice` from
`WorkspaceCheckpoint::rewind` before committing the transition.
The notice entry carries the source
events and any omitted-path references. Replaying that transition uses the
recorded evidence, even if files have changed again. File restoration
requires a separate, explicit operation outside this model API.

See [workspace references in the data model](spec/data-model.md#87-what-these-operations-do-not-roll-back).
