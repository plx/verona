//! Which immutable fragments a manual load needs on this path (#1586).
//!
//! The latest conversation request accounts for entries in its own prefix.
//! Entries added since then are pending for the next request. Never count a
//! summary, a reference in a trace, an index line or an earlier branch.

use super::{ManualBindingError, RequestPreamble, store_fragments};
use crate::{
    controls::{SettingsError, read_object},
    prepare::{entry_of, entry_source, last_conversation_input, packages::FrozenPackages},
    session::{Session, SessionError},
};
use std::collections::BTreeSet;
use verona_model::{
    capability,
    entry::{CapabilityAction, EntryBody, Retention},
    id::{EntryId, ObjectRef},
    refs::{ActorRef, SourceRef},
};
use verona_provider::adapter::{Change, SourceMap, Transformation};
use verona_skills::skill::SkillName;
use verona_types::resource::{ManualSelection, ResourceLabel};

pub(crate) fn visible_manuals(session: &Session) -> Result<BTreeSet<ObjectRef>, SettingsError> {
    let state = session.state();
    let Some(path) = state.context.head() else {
        return Ok(BTreeSet::new());
    };
    let Some(input) = last_conversation_input(state, path.epoch_id()) else {
        return Ok(capability::active(path));
    };
    let previous = state
        .context
        .revision(input.context_revision_id)
        .and_then(|revision| state.context.tree()?.path_to(revision.head));
    let Some(previous) = previous else {
        // No trustworthy path against which to verify the reported sources.
        return Ok(BTreeSet::new());
    };
    let prefix = previous.common_prefix(path);
    let attempted: BTreeSet<_> = prefix
        .iter_rev()
        .filter_map(|entry| {
            matches!(
                entry.body,
                EntryBody::Capability {
                    action: CapabilityAction::Add,
                    ..
                }
            )
            .then_some(entry.id())
        })
        .collect();
    if attempted.is_empty() {
        return Ok(capability::active(path));
    }

    let mut delivered = BTreeSet::new();
    if let Some(reference) = input.source_map_ref {
        let map: SourceMap = read_object(session, reference)?;
        for mapping in map.mappings() {
            if let Some(entry) = entry_of(&mapping.source)
                && attempted.contains(&entry)
                && mapping.source == entry_source(entry)
                && mapping.loaded_tool.is_none()
            {
                delivered.insert(entry);
            }
        }
    }
    if let Some(reference) = input.reported_transformations_ref {
        let changes: Vec<Transformation> = read_object(session, reference)?;
        for change in changes {
            if matches!(
                change.change,
                Change::Truncated { .. } | Change::Omitted { .. } | Change::OmittedBound
            ) && let Some(id) = entry_of(&change.source)
            {
                delivered.remove(&id);
            }
        }
    }
    let represented: BTreeSet<_> = input
        .included_source_refs
        .iter()
        .filter_map(|source| {
            if let SourceRef::Entry { entry } = source
                && entry.session_id == session.id()
            {
                return Some(entry.entry_id);
            }
            None
        })
        .collect();
    Ok(capability::active_among(path.entries().into_iter().filter(
        |entry| {
            !attempted.contains(&entry.id())
                || (delivered.contains(&entry.id()) && represented.contains(&entry.id()))
        },
    )))
}

fn check_eligible(session: &Session) -> Result<(), ManualBindingError> {
    if !crate::api::child_policy(session)?.allows(verona_skills::load::NAME) {
        return Err(ManualBindingError::Unavailable);
    }
    Ok(())
}

/// Resolve a command's complete opening requirements. Use the verified
/// command binding and the packages from its epoch. Keep inherited
/// requirements in that opening too, so a retry or compaction can restore
/// them. Request preparation shows each visible fragment only once.
///
/// # Errors
///
/// Refuses an ineligible caller, invalid selection or failed object write.
/// Nothing has entered the session until the opening transition commits.
pub fn command_manuals(
    session: &Session,
    packages: &FrozenPackages,
    owner: &ResourceLabel,
    selections: &[ManualSelection],
) -> Result<Vec<ObjectRef>, ManualBindingError> {
    if !selections.is_empty() {
        check_eligible(session)?;
    }
    let mut required = Vec::new();
    let mut seen = BTreeSet::new();
    for request in selections {
        let manual = packages.manual_dependency(owner, &request.label)?;
        let refs = store_fragments(session.store(), &manual, request.section.as_ref())?;
        required.extend(refs.into_iter().filter(|reference| seen.insert(*reference)));
    }
    Ok(required)
}

impl Session {
    fn manual_preamble(&self) -> Result<RequestPreamble, ManualBindingError> {
        check_eligible(self)?;
        let epoch = self.epoch().ok_or(SessionError::NoEpoch)?;
        Ok(read_object(self, epoch.preamble_ref)?)
    }

    /// Load a public manual or section in the selected region. Returns only
    /// newly added entry ids, in author order. An empty result changes nothing.
    ///
    /// # Errors
    ///
    /// An invalid selection, missing object or conflict commits no fragments.
    pub fn load_manual(
        &mut self,
        selection: &ManualSelection,
        actor: ActorRef,
    ) -> Result<Vec<EntryId>, ManualBindingError> {
        let packages = self
            .manual_preamble()?
            .load_packages(self.store())?
            .ok_or(ManualBindingError::Unavailable)?;
        let manual = packages.manual(&selection.label)?;
        let refs = store_fragments(self.store(), &manual, selection.section.as_ref())?;
        self.add_fragments(refs, actor)
    }

    /// Consult a frozen Agent Skill as plain guidance. This does not request
    /// or grant any of the permissions of a skill activation.
    ///
    /// # Errors
    ///
    /// Refuses absent or ineligible sources, inconsistent content or a stale head.
    pub fn load_imported_manual(
        &mut self,
        name: &SkillName,
        actor: ActorRef,
    ) -> Result<Vec<EntryId>, ManualBindingError> {
        let source = self
            .manual_preamble()?
            .imported_manual(self.store(), name)?
            .ok_or(ManualBindingError::Unavailable)?;
        self.add_fragments(vec![source.manual_ref], actor)
    }

    fn add_fragments(
        &mut self,
        refs: Vec<ObjectRef>,
        actor: ActorRef,
    ) -> Result<Vec<EntryId>, ManualBindingError> {
        let mut visible = visible_manuals(self)?;
        let mut ids = Vec::new();
        let mut entries = Vec::new();
        for reference in refs {
            if visible.insert(reference) {
                let id = self.next_id();
                ids.push(id);
                entries.push(capability::entry(
                    id,
                    reference,
                    CapabilityAction::Add,
                    Retention::Region,
                ));
            }
        }
        if !entries.is_empty() {
            self.commit_capabilities(entries, actor)?;
        }
        Ok(ids)
    }
}
