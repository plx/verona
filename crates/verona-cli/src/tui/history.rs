//! Pinned history and bounded reads shared by terminal views (#1637).
//!
//! Attach a reader only after a successful open. A view keeps one `Reads<V>`,
//! where V describes the page, filter or detail. Request the new view,
//! clear any obsolete projection, then call next to start a blocking job.
//! Pass the unchanged Ticket back to finish before installing any rows.
//! Try next again even on an error or a stale completion. The newest pending
//! request can then run. Cancel invalidates both pending and in-flight work.
//!
//! A link calls `App::open_journal` with a committed sequence and its own
//! panel. Leave the calling Browser intact as the return anchor. Only apply
//! and following the head change N. A writer calls `App::observe_head` with
//! the committed session and head, never with a speculative preview.

use std::collections::{BTreeMap, BTreeSet};
use verona_core::api::{ApiError, SessionReader};
use verona_model::{
    id::{ProjectId, Seq, SessionId},
    refs::EventRef,
};

/// Resolve only the requested local references through the applied pin.
/// Run on the history worker. Never retain a journal's worth of payloads.
pub(super) fn origins(
    reader: &SessionReader,
    through: Seq,
    refs: impl IntoIterator<Item = EventRef>,
) -> Result<BTreeMap<EventRef, Seq>, ApiError> {
    const BATCH: u64 = 256;
    let mut wanted: BTreeSet<_> = refs
        .into_iter()
        .filter(|r| r.session_id == reader.id())
        .collect();
    let mut found = BTreeMap::new();
    let mut after = Seq::ZERO;
    while !wanted.is_empty() && after < through {
        let end = Seq::new(after.get().saturating_add(BATCH)).min(through);
        for event in reader.events(after, end)? {
            let reference = event.event_ref();
            if wanted.remove(&reference) {
                found.insert(reference, event.seq);
            }
        }
        after = end;
    }
    Ok(found)
}

/// A snapshot identifies the open as well as its durable coordinates.
/// Reopening the same recording or applying 12 → 15 → 12 changes generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Position {
    pub project: ProjectId,
    pub session: SessionId,
    pub applied: Seq,
    pub head: Seq,
    pub generation: u64,
}

impl Position {
    pub(super) fn contains(&self, seq: Seq) -> bool {
        seq != Seq::ZERO && seq <= self.head
    }
}

#[derive(Default)]
pub(super) struct History {
    binding: Option<(Position, SessionReader)>,
    generation: u64,
    following: bool,
}

impl History {
    pub(super) fn attach(&mut self, project: ProjectId, reader: SessionReader, head: Seq) {
        self.clear();
        if head != Seq::ZERO {
            self.binding = Some((
                Position {
                    project,
                    session: reader.id(),
                    applied: head,
                    head,
                    generation: self.generation,
                },
                reader,
            ));
        }
    }

    pub(super) fn clear(&mut self) {
        self.generation += 1;
        self.binding = None;
        self.following = false;
    }

    pub(super) fn position(&self) -> Option<&Position> {
        self.binding.as_ref().map(|(position, _)| position)
    }

    pub(super) fn following(&self) -> bool {
        self.following
    }

    pub(super) fn observe_head(&mut self, session: SessionId, head: Seq) -> bool {
        let Some((position, _)) = &mut self.binding else {
            return false;
        };
        if session != position.session || head <= position.head {
            return false;
        }
        position.head = head;
        if self.following {
            position.applied = head;
        }
        self.generation += 1;
        position.generation = self.generation;
        true
    }

    pub(super) fn apply(&mut self, seq: Seq) -> bool {
        let Some((position, _)) = &mut self.binding else {
            return false;
        };
        if !position.contains(seq) {
            return false;
        }
        self.following = false;
        self.generation += 1;
        position.applied = seq;
        position.generation = self.generation;
        true
    }

    pub(super) fn toggle_follow(&mut self) {
        if self.following {
            self.following = false;
        } else if let Some(head) = self.position().map(|p| p.head) {
            self.apply(head);
            self.following = true;
        }
    }
}

/// One view's identity travels with its worker result. Project, session,
/// N and H alone cannot distinguish two requests for the same position.
#[derive(Clone, Debug)]
pub(super) struct Ticket<V> {
    pub position: Position,
    pub view: V,
    pub serial: u64,
}

pub(super) struct Reads<V> {
    serial: u64,
    running: Option<u64>,
    pending: Option<Ticket<V>>,
}

impl<V> Default for Reads<V> {
    fn default() -> Self {
        Self {
            serial: 0,
            running: None,
            pending: None,
        }
    }
}

impl<V> Reads<V> {
    pub(super) fn cancel(&mut self) {
        self.serial += 1;
        self.pending = None;
    }

    pub(super) fn request(&mut self, position: &Position, view: V) {
        self.serial += 1;
        self.pending = Some(Ticket {
            position: position.clone(),
            view,
            serial: self.serial,
        });
    }

    pub(super) fn next(&mut self, history: &History) -> Option<(Ticket<V>, SessionReader)> {
        if self.running.is_some() {
            return None;
        }
        let ticket = self.pending.take()?;
        let (current, reader) = history.binding.as_ref()?;
        if current != &ticket.position {
            return None;
        }
        self.running = Some(ticket.serial);
        Some((ticket, reader.clone()))
    }

    pub(super) fn finish(&mut self, history: &History, ticket: &Ticket<V>) -> bool {
        if self.running != Some(ticket.serial) {
            return false;
        }
        self.running = None;
        ticket.serial == self.serial && history.position() == Some(&ticket.position)
    }
}
