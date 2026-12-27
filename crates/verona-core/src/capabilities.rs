//! Snapshot capability manuals and materialize scoped loads as content (spec 11.1–11.2, #217).

mod coverage;
mod manuals;
pub use coverage::command_manuals;
pub(crate) use coverage::{ManualBudget, ManualRecords, delivered_manuals, visible_manuals};
pub use manuals::{ManualBindingError, store_fragments};

use crate::{
    prepare::{MaterializeError, RequestPreamble},
    session::{EventDraft, Session, SessionError},
};
use thiserror::Error;
use verona_content::item::{Item, Role};
use verona_model::{
    apply::Payload,
    capability::{self, Index, Manual},
    entry::{CapabilityAction, Retention},
    id::{EntryId, ObjectRef},
    refs::ActorRef,
    transition::{self, Append},
};
use verona_provider::request::{PreambleSource, RequestItem, SystemBlock, ToolLoad};
use verona_skills::snapshot::{Inclusion, Snapshot};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_types::MediaType;

const INDEX_SOURCE: PreambleSource<'static> = PreambleSource::Block("capability-index");

/// Invalid definitions or failures recording a manual or its load.
#[derive(Debug, Error)]
pub enum CapabilityRecordError {
    /// A capability definition or index was invalid.
    #[error(transparent)]
    Manual(#[from] capability::CapabilityError),
    /// A preamble already has a skill catalog.
    #[error("the preamble already has a recorded skill catalog")]
    AlreadyIndexed,
    /// The object store is unavailable or a manual cannot be found.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// The manual object could not be encoded or decoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// The new entry could not be committed.
    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Stores a valid manual, including guidance created after the epoch began.
///
/// # Errors
///
/// Reports an invalid manual or a failed object write.
pub fn store_manual(
    store: &dyn ObjectStore,
    manual: &Manual,
) -> Result<ObjectRef, CapabilityRecordError> {
    manual.validate()?;
    let bytes = serde_json::to_vec(manual)?;
    let object = store.put(&MediaType::JSON, &bytes)?;
    Ok(object.meta.object_ref())
}

fn read_manual(
    store: &dyn ObjectStore,
    reference: ObjectRef,
) -> Result<Manual, CapabilityRecordError> {
    let object = store.get(reference.as_digest())?;
    let manual: Manual = serde_json::from_slice(&object.bytes)?;
    manual.validate()?;
    Ok(manual)
}

impl RequestPreamble {
    /// Adds SDK-supplied manuals to this preamble before starting an epoch.
    /// The index advertises their names and single-line summaries. The
    /// full guidance remains in the object store until its load entry.
    ///
    /// # Errors
    ///
    /// On invalid or duplicate input or a storage error, the preamble is unchanged.
    pub fn index_manuals<'a>(
        &mut self,
        store: &dyn ObjectStore,
        manuals: impl IntoIterator<Item = &'a Manual>,
    ) -> Result<(), CapabilityRecordError> {
        let mut next = self.capability_index.clone();
        for manual in manuals {
            let reference = store_manual(store, manual)?;
            next.insert(manual, reference)?;
        }
        self.set_index(next);
        Ok(())
    }

    /// Stores the complete inventory and the selection made under the listing cap.
    /// The installed skill bodies are loaded by immutable reference. New epochs can
    /// take a new snapshot without changing earlier requests.
    ///
    /// # Errors
    /// On an invalid manual, duplicate indexed name, repeated snapshot, or storage
    /// failure the preamble is unchanged.
    pub fn index_skills(
        &mut self,
        store: &dyn ObjectStore,
        discovery: &verona_skills::discover::Discovery,
        max_listing_bytes: usize,
    ) -> Result<ObjectRef, CapabilityRecordError> {
        if self.skill_catalog_ref.is_some() {
            return Err(CapabilityRecordError::AlreadyIndexed);
        }
        let mut next = self.capability_index.clone();
        let snapshot = Snapshot::capture(
            discovery,
            max_listing_bytes,
            |manual, inclusion| -> Result<_, CapabilityRecordError> {
                let reference = store_manual(store, manual)?;
                if inclusion == Inclusion::Listed {
                    next.insert(manual, reference)?;
                }
                Ok(reference)
            },
        )?;
        let object = store.put(&MediaType::JSON, &serde_json::to_vec(&snapshot)?)?;
        let reference = object.meta.object_ref();
        self.set_index(next);
        self.skill_catalog_ref = Some(reference);
        Ok(reference)
    }

    /// A host can supply a single preamble for all sessions. Keep its other
    /// manuals when a new child cannot load installed skills (#1403).
    pub(crate) fn omit_skills(&mut self, catalog: &Snapshot) {
        let mut next = std::mem::take(&mut self.capability_index);
        for skill in &catalog.available {
            if skill.inclusion == Inclusion::Listed {
                next.remove(skill.name.as_str());
            }
        }
        self.set_index(next);
        self.skill_catalog_ref = None;
    }

    fn set_index(&mut self, next: Index) {
        if next.is_empty() {
            self.base
                .system
                .retain(|block| block.source.as_preamble() != Some(INDEX_SOURCE));
        } else {
            let block =
                SystemBlock::new(INDEX_SOURCE, format!("{}{}", Index::HEADING, next.lines()));
            if let Some(old) = self
                .base
                .system
                .iter_mut()
                .find(|b| b.source.as_preamble() == Some(INDEX_SOURCE))
            {
                *old = block;
            } else {
                self.base.system.push(block);
            }
        }
        self.capability_index = next;
    }

    /// Named manuals frozen in this epoch. Their references remain valid
    /// when source files or host configuration change.
    #[must_use]
    pub const fn capability_index(&self) -> &Index {
        &self.capability_index
    }

    /// The recorded inventory and listing decisions for this epoch's installed skills.
    #[must_use]
    pub const fn skill_catalog_ref(&self) -> Option<ObjectRef> {
        self.skill_catalog_ref
    }
}

impl Session {
    /// Records an addition or removal on the selected path. The reference
    /// may come from the epoch's index or a freshly stored manual.
    ///
    /// # Errors
    ///
    /// Reports an invalid manual, absent epoch, stale head or storage failure.
    pub fn change_capability(
        &mut self,
        reference: ObjectRef,
        action: CapabilityAction,
        retention: Retention,
        actor: ActorRef,
    ) -> Result<EntryId, CapabilityRecordError> {
        read_manual(self.store(), reference)?;
        let entry = self.next_id();
        self.commit_capabilities(
            vec![capability::entry(entry, reference, action, retention)],
            actor,
        )?;
        Ok(entry)
    }

    fn commit_capabilities(
        &mut self,
        added: Vec<transition::NewEntry>,
        actor: ActorRef,
    ) -> Result<(), SessionError> {
        if self.epoch().is_none() {
            return Err(SessionError::NoEpoch);
        }
        let event = self.next_id();
        let change = transition::load_capability(
            self.state(),
            Append {
                expected_head: self.state().head_revision_id,
                revision_id: self.next_id(),
                added,
                defined_by: self.event_ref(event),
            },
        )
        .map_err(SessionError::from)?;
        self.commit(vec![EventDraft::new(
            event,
            actor,
            Payload::ContextTransitionCommitted(Box::new(change)),
        )])?;
        Ok(())
    }
}

/// A consultation renders the original frozen manual but has a separate
/// capability identity. Only the original reference activates the skill.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Consultation {
    imported_from: ObjectRef,
    #[serde(flatten)]
    manual: Manual,
}

/// A tool load is a separate object type. Neither user text, ordinary manuals
/// nor untrusted tool output can masquerade as a function declaration.
#[derive(serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum Document {
    // Session::change_capability accepts a manual with SDK-specific fields.
    // A valid manual always wins, even when those fields resemble a load.
    Consultation(Consultation),
    Manual(Manual),
    Tool(ToolLoad),
}

pub(crate) fn materialize(
    store: &dyn ObjectStore,
    entry: EntryId,
    action: CapabilityAction,
    reference: ObjectRef,
) -> Result<RequestItem, MaterializeError> {
    Ok(placement(store, entry, action, reference)?.0)
}

pub(crate) fn placement(
    store: &dyn ObjectStore,
    entry: EntryId,
    action: CapabilityAction,
    reference: ObjectRef,
) -> Result<(RequestItem, ObjectRef), MaterializeError> {
    let object = store.get(reference.as_digest())?;
    let (item, original) = decode_placement(&object.bytes, entry, action)?;
    Ok((item, original.unwrap_or(reference)))
}

/// Render a recorded manual or tool definition for preparation and inspection.
/// The returned item includes the portable text even for a native tool load.
///
/// # Errors
///
/// Reports an invalid capability document or manual.
pub fn decode_document(
    bytes: &[u8],
    entry: EntryId,
    action: CapabilityAction,
) -> Result<RequestItem, MaterializeError> {
    Ok(decode_placement(bytes, entry, action)?.0)
}

fn decode_placement(
    bytes: &[u8],
    entry: EntryId,
    action: CapabilityAction,
) -> Result<(RequestItem, Option<ObjectRef>), MaterializeError> {
    let source = crate::prepare::entry_source(entry);
    let mut original = None;
    let item = match serde_json::from_slice::<Document>(bytes)? {
        Document::Consultation(consulted) => {
            let manual = consulted.manual;
            manual.validate()?;
            // SDK manuals may carry arbitrary fields. Only share a placement
            // with the exact immutable manual that supplied these bytes.
            if ObjectRef::of(&serde_json::to_vec(&manual)?) == consulted.imported_from {
                original = Some(consulted.imported_from);
            }
            RequestItem::new(source, manual_item(&manual, action))
        }
        Document::Manual(manual) => {
            manual.validate()?;
            RequestItem::new(source, manual_item(&manual, action))
        }
        Document::Tool(load) if action == CapabilityAction::Add => {
            let mut item = RequestItem::new(source, load.manual());
            item.tool_load = Some(load);
            item
        }
        Document::Tool(load) => RequestItem::new(
            source,
            Item::text(
                Role::User,
                format!("Tool {} is no longer loaded.", load.name),
            ),
        ),
    };
    Ok((item, original))
}

/// Canonical content for a manual addition or removal.
#[must_use]
pub fn manual_item(manual: &Manual, action: CapabilityAction) -> Item {
    let text = match action {
        CapabilityAction::Add => format!("Capability {}:\n{}", manual.name, manual.body),
        CapabilityAction::Remove => format!("Capability {} is no longer loaded.", manual.name),
    };
    Item::text(Role::User, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionEnv;
    use std::sync::Arc;
    use verona_model::capability::active;
    use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};

    #[test]
    fn late_manuals_and_the_initial_index_replay_independently() {
        let env = SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().unwrap()),
            Arc::new(MemoryObjectStore::new()),
        );
        let mut session = Session::create(env.clone()).unwrap();
        let manual = Manual {
            name: "guide".into(),
            description: "When writing reports.".into(),
            body: "original manual".into(),
        };
        let mut preamble = RequestPreamble::default();
        preamble.index_manuals(session.store(), [&manual]).unwrap();
        let before = preamble.to_bytes().unwrap();
        assert!(preamble.index_manuals(session.store(), [&manual]).is_err());
        assert_eq!(preamble.to_bytes().unwrap(), before);
        let epoch = session.start_epoch(&preamble).unwrap();
        let updated = Manual {
            body: "new manual".into(),
            ..manual
        };
        let late = store_manual(session.store(), &updated).unwrap();
        let early = preamble.capability_index().get("guide").unwrap().reference;
        assert_ne!(early, late);
        session
            .change_capability(
                late,
                CapabilityAction::Add,
                Retention::Region,
                ActorRef::User,
            )
            .unwrap();
        let mut session = Session::open(env, session.id()).unwrap();
        let frozen: RequestPreamble =
            crate::controls::read_object(&session, epoch.preamble_ref).unwrap();
        assert_eq!(
            frozen.capability_index().get("guide").unwrap().reference,
            early
        );
        assert_eq!(
            read_manual(session.store(), early).unwrap().body,
            "original manual"
        );
        assert_eq!(
            active(session.state().context.head().unwrap()),
            [late].into_iter().collect()
        );
        session
            .change_capability(
                late,
                CapabilityAction::Remove,
                Retention::Region,
                ActorRef::User,
            )
            .unwrap();
        assert!(active(session.state().context.head().unwrap()).is_empty());
    }
}
