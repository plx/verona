//! Pinned history and bounded reads shared by terminal views (#1637).
//!
//! Attach a reader only after a successful open. A view keeps one `Reads<V>`,
//! where V describes the page, filter or detail. Request the new view,
//! clear any obsolete projection, then call next to start a blocking job.
//! Pass the unchanged Ticket back to finish before installing any rows.
//! Try next again even on an error or a stale completion. The newest pending
//! request can then run. Cancel invalidates both pending and in-flight work.
//! Use `request_at_pin` only when the read is bounded by N. A page that
//! depends on H must still use `request`, including while N is pinned.
//!
//! Resolved links call `App::open_origin` with a committed sequence.
//! Leave the calling Browser intact as the return anchor. Only apply
//! and following the head change N. A writer calls `App::observe_head` with
//! the committed session and head, never with a speculative preview.

use std::collections::{BTreeMap, BTreeSet};
use verona_core::api::{ApiError, SessionReader};
use verona_model::{
    id::{InvocationId, ProjectId, Seq, SessionId},
    refs::{ActorRef, EventRef},
};

/// An entry can cite a model invocation even when the harness wrote it.
/// Keep just the model's identity from the defining envelope, never the
/// payload or a private actor name. Other panels need only the sequence.
#[derive(Clone, Copy)]
pub(super) struct EventOrigin {
    pub seq: Seq,
    pub model_invocation: Option<InvocationId>,
}

impl From<EventOrigin> for Seq {
    fn from(origin: EventOrigin) -> Self {
        origin.seq
    }
}

/// Resolve only the requested local references through the applied pin.
/// Run on the history worker. Never retain a journal's worth of payloads.
pub(super) fn origins<T: From<EventOrigin>>(
    reader: &SessionReader,
    through: Seq,
    refs: impl IntoIterator<Item = EventRef>,
) -> Result<BTreeMap<EventRef, T>, ApiError> {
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
                let origin = EventOrigin {
                    seq: event.seq,
                    model_invocation: match event.actor {
                        ActorRef::Model { invocation_id } => invocation_id,
                        _ => None,
                    },
                };
                found.insert(reference, origin.into());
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
    /// Moving H alone leaves the committed prefix through N intact.
    /// Reopening the session or reapplying the same N invalidates it.
    pub(super) fn same_pin(&self, other: &Self) -> bool {
        self.project == other.project
            && self.session == other.session
            && self.applied == other.applied
            && self.generation == other.generation
    }

    pub(super) fn contains(&self, seq: Seq) -> bool {
        seq != Seq::ZERO && seq <= self.head
    }
}

/// Opening a summary and explicitly pinning its last event show the
/// same N and H. Only the latter is a request to keep N across Resume.
#[derive(Default, Eq, PartialEq)]
enum Tracking {
    #[default]
    Initial,
    Pinned,
    Following,
}

#[derive(Default)]
pub(super) struct History {
    binding: Option<(Position, SessionReader)>,
    generation: u64,
    tracking: Tracking,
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
        self.tracking = Tracking::Initial;
    }

    pub(super) fn position(&self) -> Option<&Position> {
        self.binding.as_ref().map(|(position, _)| position)
    }

    pub(super) fn following(&self) -> bool {
        self.tracking == Tracking::Following
    }

    pub(super) fn resume_pin(&self, project: &ProjectId, session: SessionId) -> Option<Seq> {
        let position = self.position()?;
        (&position.project == project
            && position.session == session
            && (self.tracking == Tracking::Pinned || position.applied < position.head))
            .then_some(position.applied)
    }

    pub(super) fn observe_head(&mut self, session: SessionId, head: Seq) -> bool {
        let Some((position, _)) = &mut self.binding else {
            return false;
        };
        if session != position.session || head <= position.head {
            return false;
        }
        position.head = head;
        if self.tracking == Tracking::Following {
            position.applied = head;
            self.generation += 1;
            position.generation = self.generation;
        }
        true
    }

    pub(super) fn apply(&mut self, seq: Seq) -> bool {
        let Some((position, _)) = &mut self.binding else {
            return false;
        };
        if !position.contains(seq) {
            return false;
        }
        self.tracking = Tracking::Pinned;
        self.generation += 1;
        position.applied = seq;
        position.generation = self.generation;
        true
    }

    pub(super) fn toggle_follow(&mut self) {
        if self.following() {
            self.tracking = Tracking::Pinned;
        } else if let Some(head) = self.position().map(|p| p.head) {
            self.apply(head);
            self.tracking = Tracking::Following;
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
    pub pin_only: bool,
}

impl<V> Ticket<V> {
    fn matches_position(&self, current: &Position) -> bool {
        self.position.same_pin(current) && (self.pin_only || self.position.head == current.head)
    }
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
        self.enqueue(position, view, false);
    }

    pub(super) fn request_at_pin(&mut self, position: &Position, view: V) {
        self.enqueue(position, view, true);
    }

    fn enqueue(&mut self, position: &Position, view: V, pin_only: bool) {
        self.serial += 1;
        self.pending = Some(Ticket {
            position: position.clone(),
            view,
            serial: self.serial,
            pin_only,
        });
    }

    pub(super) fn next(&mut self, history: &History) -> Option<(Ticket<V>, SessionReader)> {
        if self.running.is_some() {
            return None;
        }
        let ticket = self.pending.take()?;
        let (current, reader) = history.binding.as_ref()?;
        if !ticket.matches_position(current) {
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
        ticket.serial == self.serial
            && history
                .position()
                .is_some_and(|p| ticket.matches_position(p))
    }
}
