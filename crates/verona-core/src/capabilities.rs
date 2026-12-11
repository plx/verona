//! Snapshot capability manuals and materialize scoped loads as content (spec 11.1–11.2, #217).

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
use verona_provider::request::SystemBlock;
use verona_store::objects::{Digest, MediaType, ObjectError, ObjectStore};

const INDEX_SOURCE: &str = "preamble:capability-index";

/// Invalid definitions or failures recording a manual or its load.
#[derive(Debug, Error)]
pub enum Error {
    /// A capability definition or index was invalid.
    #[error(transparent)]
    Manual(#[from] capability::Error),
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
pub fn store_manual(store: &dyn ObjectStore, manual: &Manual) -> Result<ObjectRef, Error> {
    manual.validate()?;
    let bytes = serde_json::to_vec(manual)?;
    let object = store.put(&MediaType::JSON, &bytes)?;
    Ok(ObjectRef::from_digest(*object.meta.digest.as_bytes()))
}

fn read_manual(store: &dyn ObjectStore, reference: ObjectRef) -> Result<Manual, Error> {
    let object = store.get(&Digest::from_bytes(*reference.digest()))?;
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
    ) -> Result<(), Error> {
        let mut next = self.capability_index.clone();
        for manual in manuals {
            let reference = store_manual(store, manual)?;
            next.insert(manual, reference)?;
        }
        if !next.is_empty() {
            let block = SystemBlock::new(
                INDEX_SOURCE,
                format!("Available capabilities:\n{}", next.lines()),
            );
            if let Some(old) = self
                .base
                .system
                .iter_mut()
                .find(|b| b.source.as_str() == INDEX_SOURCE)
            {
                *old = block;
            } else {
                self.base.system.push(block);
            }
        }
        self.capability_index = next;
        Ok(())
    }

    /// Named manuals frozen in this epoch. Their references remain valid
    /// when source files or host configuration change.
    #[must_use]
    pub const fn capability_index(&self) -> &Index {
        &self.capability_index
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
    ) -> Result<EntryId, Error> {
        read_manual(self.store(), reference)?;
        if self.epoch().is_none() {
            return Err(SessionError::NoEpoch.into());
        }
        let event = self.next_id();
        let entry = self.next_id();
        let change = transition::load_capability(
            self.state(),
            Append {
                expected_head: self.state().head_revision_id,
                revision_id: self.next_id(),
                added: vec![capability::entry(entry, reference, action, retention)],
                defined_by: self.event_ref(event),
            },
        )
        .map_err(SessionError::from)?;
        self.commit(vec![EventDraft::new(
            event,
            actor,
            Payload::ContextTransitionCommitted(Box::new(change)),
        )])?;
        Ok(entry)
    }
}

pub(crate) fn materialize(
    store: &dyn ObjectStore,
    action: CapabilityAction,
    reference: ObjectRef,
) -> Result<Item, MaterializeError> {
    let manual = read_manual(store, reference).map_err(|e| MaterializeError(e.to_string()))?;
    Ok(manual_item(&manual, action))
}

/// Canonical content for a manual addition or removal, shared by request preparation and inspection.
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
