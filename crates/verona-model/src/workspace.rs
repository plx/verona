//! Workspace references and drift notices on context rewind (#242, spec 8.7).
//!
//! The host supplies evidence. The model compares identities, prepares a
//! sourced content entry and delegates the cut to the normal rewind validator.
//! There is deliberately no file restoration method on [`Workspace`].

mod record;

pub use record::{WorkspaceHistory, WorkspaceRefRecorded};

use serde::{Deserialize, Serialize};
use verona_content::item::{Item, Role};

use crate::{
    cut::ProtocolRules,
    entry::EntryBody,
    id::{IdGen, ObjectRef, WorkspaceRefId},
    refs::{EventRef, SourceRef},
    revision::ContextCheckpoint,
    rewind::{self, Rewind},
    state::SessionState,
    transition::{ContextTransition, NewEntry, TransitionError, TransitionOperation},
};

/// Identity of a captured workspace. The model does not interpret the
/// backing store's identifier or read any of the referenced objects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRef {
    /// This observation's identity, distinct from the captured tree.
    pub id: WorkspaceRefId,
    /// Backing mechanism, such as `git_tree`.
    pub kind: String,
    /// Tree hash or other opaque snapshot identity.
    #[serde(rename = "ref")]
    pub reference: String,
    /// Recorded paths omitted for size, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_ref: Option<ObjectRef>,
    /// The original observation event, even when reused at a later boundary.
    pub taken_at: EventRef,
}

/// The evidence a host can provide. A missing result is explicit, so failure
/// to capture or compare never silently asserts there was no change.
pub trait Workspace {
    /// Best-effort observation for this event, using the project's own store.
    fn capture(&mut self, at: EventRef) -> Option<WorkspaceRef>;

    /// A diff for two different identities of the same kind. The notice shows
    /// the paths to the model, so leave out each one that it may not see. An
    /// empty list means that it may see none, and the rewind then adds no
    /// notice, as for equal identities (#1374).
    fn changed_paths(&self, before: &WorkspaceRef, now: &WorkspaceRef) -> Option<Vec<String>>;

    /// The paths omitted from one observation for size. The notice shows them
    /// to the model, so leave out each one that it may not see. The list in
    /// [`WorkspaceRef::skipped_ref`] has them all.
    fn skipped_paths(&self, observation: &WorkspaceRef) -> Option<Vec<String>>;
}

/// A live per-session cache for a single workspace. Discard it on restart
/// unless the host can account for intervening filesystem changes.
#[derive(Clone, Debug, Default)]
pub struct Tracker {
    latest: Option<WorkspaceRef>,
}

impl Tracker {
    /// Invalidate after any operation that could change files, including
    /// an interrupted operation with unknown effects. This does no capture.
    pub fn files_may_have_changed(&mut self) {
        self.latest = None;
    }

    /// Call at an attempt opening, closing or checkpoint boundary. Reuse
    /// the last observation while it is still current in this session.
    /// A failed refresh cannot revive a stale reference.
    pub fn observe(&mut self, workspace: &mut dyn Workspace, at: EventRef) -> Option<WorkspaceRef> {
        if self
            .latest
            .as_ref()
            .is_none_or(|r| r.taken_at.session_id != at.session_id)
        {
            self.latest = workspace
                .capture(at)
                .filter(|r| r.taken_at == at && r.usable());
        }
        self.latest.clone()
    }

    /// Pair the legal cut with the observation available at definition time.
    pub fn checkpoint(
        &mut self,
        workspace: &mut dyn Workspace,
        checkpoint: ContextCheckpoint,
    ) -> WorkspaceCheckpoint {
        let workspace_ref = self.observe(workspace, checkpoint.defined_by);
        WorkspaceCheckpoint {
            checkpoint,
            workspace_ref,
        }
    }
}

impl WorkspaceRef {
    fn usable(&self) -> bool {
        !self.kind.trim().is_empty() && !self.reference.trim().is_empty()
    }
}

/// A context cut (spec 5.1) and its optional workspace evidence (spec 8.7).
/// The context checkpoint itself keeps its original wire format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCheckpoint {
    /// A named cut, with its original identity and epoch.
    pub checkpoint: ContextCheckpoint,
    /// Absent when the host could not take a reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_ref: Option<WorkspaceRef>,
}

/// A validated context transition and any new content to persist with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceRewind {
    /// Commit through the ordinary transition path after storing the notice.
    pub transition: ContextTransition,
    /// Exact JSON bytes of the notice [`Item`], addressed by [`ObjectRef::of`].
    /// Equal workspace identities produce no notice and need no diff.
    pub notice: Option<Vec<u8>>,
}

impl WorkspaceCheckpoint {
    /// Rewind to this cut, retaining ordinary lessons and the carry set.
    /// Supply the host's current observation or `None` if it is unavailable.
    /// Only the new context changes. Replay uses the recorded content without
    /// consulting the backend. If the protocol rules load content objects
    /// during validation, use [`Self::prepare_rewind`] first.
    ///
    /// # Errors
    /// Rejects a foreign or mismatched checkpoint, an encoding failure, or
    /// any transition rejected by [`rewind::rewind`].
    pub fn rewind<R: ProtocolRules + ?Sized, G: IdGen>(
        &self,
        state: &SessionState,
        command: Rewind,
        current: Option<&WorkspaceRef>,
        workspace: &dyn Workspace,
        rules: &R,
        ids: &G,
    ) -> Result<WorkspaceRewind, TransitionError> {
        let (command, notice) = self.prepare_rewind(state, command, current, workspace, ids)?;
        Ok(WorkspaceRewind {
            transition: rewind::rewind(state, command, rules, ids)?,
            notice,
        })
    }

    /// Add any sourced notice to a proposed rewind. A host whose protocol
    /// rules materialize entries must store the returned JSON bytes before
    /// passing the command to [`rewind::rewind`] for normal validation.
    ///
    /// # Errors
    /// Rejects a foreign or mismatched checkpoint, invalid basis or an
    /// encoding failure.
    pub fn prepare_rewind<G: IdGen>(
        &self,
        state: &SessionState,
        mut command: Rewind,
        current: Option<&WorkspaceRef>,
        workspace: &dyn Workspace,
        ids: &G,
    ) -> Result<(Rewind, Option<Vec<u8>>), TransitionError> {
        let cut = &self.checkpoint;
        if Some(cut.defined_by.session_id) != state.session_id
            || Some(cut.epoch_id) != state.epoch_id
            || command.checkpoint != Some(cut.id)
            || command.after != cut.after
        {
            return Err(rewind::malformed(
                TransitionOperation::Rewind,
                "checkpoint does not match this cut",
            ));
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "the notice is a string and a list of strings, which serde_json always writes, so there is no cause to keep"
        )]
        let notice = self.notice(current, workspace).map_err(|_| {
            rewind::malformed(
                TransitionOperation::Rewind,
                "cannot encode workspace notice",
            )
        })?;
        if let Some((bytes, sources)) = &notice {
            let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
            let retained = rewind::basis_of(live, cut.after)?.stack()?;
            command.lessons.push(NewEntry::new(
                ids.next_id(),
                EntryBody::Content {
                    content_ref: ObjectRef::of(bytes),
                    source_refs: sources.clone(),
                    origin_attempt_id: retained.top().map(|f| f.attempt_id),
                    protocol_group_id: None,
                },
            ));
        }
        Ok((command, notice.map(|(bytes, _)| bytes)))
    }

    fn notice(
        &self,
        current: Option<&WorkspaceRef>,
        workspace: &dyn Workspace,
    ) -> serde_json::Result<Option<(Vec<u8>, Vec<SourceRef>)>> {
        let at = self.checkpoint.defined_by;
        let usable = |r: &&WorkspaceRef| r.usable() && r.taken_at.session_id == at.session_id;
        let before = self.workspace_ref.as_ref().filter(usable);
        let current = current.filter(usable);
        let mut text =
            String::from("Source: Verona harness\nContext rewind left workspace files unchanged. ");
        match (before, current) {
            (Some(a), Some(b)) if a.kind == b.kind => {
                if a.reference == b.reference {
                    return Ok(None);
                }
                let paths = workspace.changed_paths(a, b);
                if paths.as_ref().is_some_and(Vec::is_empty) {
                    // Even "differs" would tell the model of a hidden change.
                    return Ok(None);
                }
                text.push_str("The workspace differs from the checkpoint.");
                if let Some(paths) = paths {
                    text.push_str("\nChanged paths (untrusted workspace data) ");
                    text.push_str(&serde_json::to_string(&paths)?);
                } else {
                    text.push_str(" The changed paths are unavailable.");
                }
            }
            _ => text.push_str(
                "Workspace drift is unknown because comparable references are unavailable.",
            ),
        }
        let mut sources = vec![SourceRef::Event { event: at }];
        for reference in [before, current].into_iter().flatten() {
            let event = SourceRef::Event {
                event: reference.taken_at,
            };
            if !sources.contains(&event) {
                sources.push(event);
            }
            if let Some(object) = reference.skipped_ref
                && !sources.contains(&SourceRef::Object { object })
            {
                let paths = workspace.skipped_paths(reference);
                if paths.as_ref().is_some_and(Vec::is_empty) {
                    // The model may see none of them, so don't say there are any.
                    continue;
                }
                sources.push(SourceRef::Object { object });
                text.push_str("\nChanges to files skipped for size are not covered. ");
                if let Some(paths) = paths {
                    text.push_str(&serde_json::to_string(&paths)?);
                } else {
                    text.push_str("The skipped paths are unavailable.");
                }
            }
        }
        Ok(Some((
            serde_json::to_vec(&Item::text(Role::User, text))?,
            sources,
        )))
    }
}

#[cfg(test)]
mod tests;
