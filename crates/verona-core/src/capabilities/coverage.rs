//! Which immutable fragments a manual load needs on this path (#1586).
//!
//! The latest conversation request accounts for entries in its own prefix.
//! Entries added since then are pending for the next request. Never count a
//! summary, a reference in a trace, an index line or an earlier branch.

use super::{Consultation, ManualBindingError, RequestPreamble, store_fragments};
use crate::{
    controls::{SettingsError, read_object, read_stored_object},
    prepare::{entry_of, entry_source, last_conversation_input, packages::FrozenPackages},
    session::{Session, SessionError},
};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Arc,
};
use verona_config::packages::PackageInventory;
use verona_model::{
    capability,
    entry::{CapabilityAction, EntryBody, Retention},
    id::{EntryId, ObjectRef, SessionId},
    invocation::InvocationInput,
    refs::{ActorRef, SourceRef},
};
use verona_provider::adapter::{Change, SourceMap, Transformation};
use verona_skills::scope::ManualReferences;
use verona_skills::skill::SkillName;
use verona_skills::snapshot::ManualFragment;
use verona_store::objects::ObjectStore;
use verona_types::resource::{ManualSelection, ResourceLabel};
use verona_types::{ByteSize, resource::ResourceName};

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

    let delivered = delivered_manuals(session.store(), session.id(), input)?;
    Ok(capability::active_among(path.entries().into_iter().filter(
        |entry| !attempted.contains(&entry.id()) || delivered.contains(&entry.id()),
    )))
}

/// A materialized entry may still have been left out by the provider adapter.
/// Require both a direct placement and the receipt for the complete source.
pub(crate) fn delivered_manuals(
    store: &dyn ObjectStore,
    session: SessionId,
    input: &InvocationInput,
) -> Result<BTreeSet<EntryId>, SettingsError> {
    let mut delivered = BTreeSet::new();
    if let Some(reference) = input.source_map_ref {
        let map: SourceMap = read_stored_object(store, reference)?;
        for mapping in map.mappings() {
            if let Some(entry) = entry_of(&mapping.source)
                && mapping.source == entry_source(entry)
                && mapping.loaded_tool.is_none()
            {
                delivered.insert(entry);
            }
        }
    }
    if let Some(reference) = input.reported_transformations_ref {
        let changes: Vec<Transformation> = read_stored_object(store, reference)?;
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
    Ok(input
        .included_source_refs
        .iter()
        .filter_map(|source| {
            if let SourceRef::Entry { entry } = source
                && entry.session_id == session
                && delivered.contains(&entry.entry_id)
            {
                return Some(entry.entry_id);
            }
            None
        })
        .collect())
}

fn check_eligible(session: &Session) -> Result<(), ManualBindingError> {
    if !crate::api::child_policy(session)?.allows(verona_types::BuiltinTool::LoadSkill.name()) {
        return Err(ManualBindingError::Unavailable);
    }
    Ok(())
}

/// Apply the same admission limit before caching previews and recording
/// manual requirements. Distinct labels may reuse the same large assets.
/// Each caller charges one complete manual per distinct label (#1595).
pub(crate) struct ManualBudget {
    remaining: ByteSize,
}

impl ManualBudget {
    pub(crate) const fn new() -> Self {
        Self {
            remaining: PackageInventory::MAX_CAPTURE_BYTES,
        }
    }

    pub(crate) fn charge(
        &mut self,
        fragments: &[ManualFragment],
    ) -> Result<(), ManualBindingError> {
        for fragment in fragments {
            let size = ByteSize::from_len(fragment.manual().body.len());
            self.remaining = ByteSize::new(
                self.remaining
                    .get()
                    .checked_sub(size.get())
                    .ok_or(ManualBindingError::Limit)?,
            );
        }
        Ok(())
    }
}

/// One registration pass for a fixed requester. Reusing an asset in many
/// manuals must not turn a bounded inventory into unbounded object writes.
pub(crate) struct ManualRecords<'a> {
    session: &'a Session,
    packages: &'a FrozenPackages,
    owner: Option<&'a ResourceLabel>,
    budget: ManualBudget,
    records: BTreeMap<ResourceLabel, (Arc<ManualReferences>, String)>,
}

impl<'a> ManualRecords<'a> {
    pub(crate) fn new(
        session: &'a Session,
        packages: &'a FrozenPackages,
        owner: Option<&'a ResourceLabel>,
    ) -> Self {
        Self {
            session,
            packages,
            owner,
            budget: ManualBudget::new(),
            records: BTreeMap::new(),
        }
    }

    pub(crate) fn register(
        &mut self,
        label: &ResourceLabel,
    ) -> Result<&(Arc<ManualReferences>, String), ManualBindingError> {
        match self.records.entry(label.clone()) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let manual = match self.owner {
                    Some(owner) => self.packages.manual_dependency(owner, label)?,
                    None => self.packages.manual(label)?,
                };
                let fragments = manual.select(None)?;
                self.budget.charge(fragments)?;
                let references = store_fragments(self.session.store(), &manual, None)?;
                let records = ManualReferences::new(&manual, references)?;
                let mut summary = fragments[0].manual().description.clone();
                let keys: Vec<_> = fragments
                    .iter()
                    .filter_map(|f| f.section().map(ResourceName::as_str))
                    .collect();
                if !keys.is_empty() {
                    summary.push_str(" (sections: ");
                    summary.push_str(&keys.join(", "));
                    summary.push(')');
                }
                Ok(entry.insert((Arc::new(records), summary)))
            }
        }
    }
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
    let mut records = ManualRecords::new(session, packages, Some(owner));
    let mut required = Vec::new();
    let mut seen = BTreeSet::new();
    let mut selected = BTreeSet::new();
    for request in selections {
        if !selected.insert(request) {
            continue;
        }
        let (manual, _) = records.register(&request.label)?;
        let refs = manual.select(request.section.as_ref())?;
        required.extend(
            refs.iter()
                .copied()
                .filter(|reference| seen.insert(*reference)),
        );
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
        self.add_fragments(refs, actor, visible_manuals(self)?)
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
        let visible = visible_manuals(self)?;
        let refs = self
            .missing_consultation(name, &visible)?
            .into_iter()
            .collect();
        self.add_fragments(refs, actor, visible)
    }

    /// Restoring an omitted body must preserve the exact entry that owns
    /// the permission, even when the caller is retrying an activation.
    pub(crate) fn missing_consultation(
        &self,
        name: &SkillName,
        visible: &BTreeSet<ObjectRef>,
    ) -> Result<Option<ObjectRef>, ManualBindingError> {
        let (source, manual) = self
            .manual_preamble()?
            .imported_guidance(self.store(), name)?
            .ok_or(ManualBindingError::Unavailable)?;
        if visible.contains(&source.manual_ref) {
            return Ok(None);
        }
        let guidance = self.put_json(&Consultation {
            imported_from: source.manual_ref,
            manual,
        })?;
        Ok((!visible.contains(&guidance)).then_some(guidance))
    }

    fn add_fragments(
        &mut self,
        refs: Vec<ObjectRef>,
        actor: ActorRef,
        mut visible: BTreeSet<ObjectRef>,
    ) -> Result<Vec<EntryId>, ManualBindingError> {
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
