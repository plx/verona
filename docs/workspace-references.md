# Workspace references on rewind

A context rewind leaves files where they are. Library hosts can use
`verona_model::workspace` to record what the workspace looked like at a
checkpoint and tell the model about later changes. The host supplies a
`Workspace` implementation for capture, path comparisons and skipped-file
lists. The data model performs no filesystem operations.

## Capturing evidence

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
leaves the reference absent.

## Preparing a rewind

Pass the chosen cut, the host's current reference and the accepted rewind
proposal to `WorkspaceCheckpoint::rewind`. Equal tree identities of the same
kind require no comparison. If the identities differ, the notice reports
the changed paths when available. If a reference is missing or incomparable,
the notice says drift is unknown. Skipped paths are outside the comparison.

Persist the returned `notice` bytes as a JSON content object before
committing the returned transition. Its content entry carries the source
events and any omitted-path references. Replaying that transition uses the
recorded evidence, even if files have changed again. File restoration
requires a separate, explicit operation outside this model API.

See [workspace references in the data model](spec/data-model.md#87-what-these-operations-do-not-roll-back).
