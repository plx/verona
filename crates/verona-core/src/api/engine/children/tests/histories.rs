//! Two sessions share one operation and one message, and either can stop
//! between two commits (#535).
//!
//! Each session has its own journal, and no transaction spans both. A
//! transfer is `operation.transferred` in one journal and later
//! `operation.adopted` in the other. A delivery is `message.sent` in one and
//! later `message.received` in the other. The histories stop a session in
//! those gaps, reopen it from disk, and repeat or delay the second half.
//!
//! [`World`] opens each session over its own [`ProjectStore`] on one project
//! directory, as two processes would. After each [`Action`], [`audit`] reads
//! the raw rows of both journals. The test compares them and the live states
//! with what it expects. It lives here because [`publish`] and [`receive`]
//! are private to the engine.
//!
//! The histories check what must never happen. Nothing promises that the
//! operation settles or the message arrives unless both sessions restart and
//! both halves are retried. [`DRAIN`] does that at the end of each history.
//!
//! # What stays untested
//!
//! - A stop inside one commit or one object write, power loss and `fsync`
//!   (#536). A stop here drops the session and its connections, not the
//!   process, and the observer keeps its own connections open.
//! - Two writers at once, the writer lease and waits for SQLite locks.
//! - The engine's own transfers. It moves no operation to another session
//!   yet (#253), so the test commits both halves itself. The message does go
//!   through the engine's [`publish`] and [`receive`].
//! - What a handoff to a new session must do (#543).
//! - Which process still runs the operation. The journals say only who may
//!   record its outcome.
//! - A forged adoption. A recipient's reducer cannot read the donor's
//!   journal, so only the audit sees that a transfer never happened.
//! - How the recipient handles the message. The engine records no
//!   `message.disposition_recorded` yet.
//! - Tools and model requests after a restart. `tests/engine_api` covers
//!   them.

mod audit;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Weak},
};

use proptest::{
    collection::vec,
    prelude::*,
    test_runner::{RngAlgorithm, TestRng, TestRunner},
};
use tempfile::TempDir;
use verona_model::{
    apply::{ApplyError, Payload},
    event::{EventKind, RawEvent},
    id::{MessageId, ObjectRef, Seq, SequentialIdGen, SessionId},
    operation::{
        OperationAdopted, OperationAnchor, OperationCancellationRequested, OperationDisposition,
        OperationDispositionKind, OperationOutcomeUnknown, OperationOwner, OperationRecord,
        OperationSettled, OperationStarted, OperationState, OperationTransfer,
    },
    refs::{ActorRef, EventRef},
    state::SessionState,
};
use verona_store::{catalog::ModelIndexer, journal::Journal, layout::ProjectStore};
use verona_testkit::simulation::JournalCheck;
use verona_types::time::ManualClock;

use crate::{
    api::engine::children::{publish, receive, sent},
    prepare::RequestPreamble,
    recovery::reconcile,
    session::{EventDraft, Session, SessionEnv, SessionError},
};
use Action::{
    Adopt, AdoptAgain, Deliver, Give, Include, LateCancellation, LateReports, Recover, Send,
    Settle, Stop,
};
use Side::{A, B};
use audit::{Facts, Message, audit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// The session that requested the operation.
    A,
    B,
}

impl Side {
    const fn other(self) -> Self {
        match self {
            A => B,
            B => A,
        }
    }
}

/// One step of a history. A step that cannot apply yet does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// The owner gives the operation to the other session.
    Give,
    /// The recipient adopts it, using the receipt in the donor's journal.
    Adopt,
    /// Drops the sessions and their stores. The next use of each opens it
    /// from disk.
    Stop(&'static [Side]),
    /// Restarts the session twice, each time with the engine's recovery.
    Recover(Side),
    /// Every adoption so far arrives again.
    AdoptAgain,
    /// Each former owner reports every outcome, and gives the operation away.
    LateReports,
    /// The last donor records a cancellation request.
    LateCancellation,
    /// The sender publishes the message, or repeats it.
    Send,
    /// The message arrives from the sender's journal, or arrives again.
    Deliver,
    /// The recipient puts what it received into its context.
    Include,
    /// The owner records the operation's result.
    Settle,
}

/// Restarts both sessions and retries each half that may be missing.
const DRAIN: [Action; 10] = [
    Stop(&[A, B]),
    Send,
    Send,
    Deliver,
    Include,
    Deliver,
    Include,
    Adopt,
    Settle,
    Stop(&[A, B]),
];

#[derive(Debug, Clone)]
struct History {
    /// The operation's state before it first moves.
    start: OperationState,
    sender: Side,
    actions: Vec<Action>,
}

fn histories() -> impl Strategy<Value = History> {
    let side = prop_oneof![Just(A), Just(B)];
    let stop = prop_oneof![Just(Stop(&[A])), Just(Stop(&[B])), Just(Stop(&[A, B]))];
    let noise = prop_oneof![
        4 => stop,
        5 => side.clone().prop_map(Recover),
        4 => Just(AdoptAgain),
        3 => Just(LateReports),
        1 => Just(LateCancellation),
        4 => Just(Send),
        5 => Just(Deliver),
        1 => Just(Include),
    ];
    let some = |most| vec(noise.clone(), 0..=most);
    let leg = (some(2), some(4), some(2))
        .prop_map(|(before, gap, after)| [before, vec![Give], gap, vec![Adopt], after].concat());
    let legs = prop_oneof![1 => vec(leg.clone(), 1..=2), 2 => vec(leg, 3..=4)];
    // Some histories stop after a transfer, and `DRAIN` has to finish it.
    let end = prop_oneof![
        3 => Just(vec![LateReports, Settle]),
        1 => Just(vec![Give]),
    ];
    // A restart cancels an operation that has not started. It then moves no
    // further, so few histories begin with one.
    let start = prop_oneof![
        1 => Just(OperationState::Requested),
        5 => Just(OperationState::Running),
        1 => Just(OperationState::CancellationRequested),
        1 => Just(OperationState::Unknown),
    ];
    (start, side, legs, end, some(3)).prop_map(|(start, sender, legs, end, tail)| History {
        start,
        sender,
        actions: [legs.concat(), end, tail].concat(),
    })
}

/// One session, with what the test last saw of it.
struct Party {
    id: SessionId,
    /// `None` while the session is stopped.
    session: Option<Session>,
    /// Dangling once the session has let go of its store.
    store: Weak<ProjectStore>,
    /// How often the session was opened again.
    reopened: usize,
    /// A reopen must rebuild exactly this.
    state: SessionState,
    rows: Vec<RawEvent>,
}

struct Transfer {
    from: Side,
    /// The receipt that the donor's journal must give.
    receipt: OperationAdopted,
    adopted: bool,
    /// How often each session had been reopened at the transfer.
    reopened: [usize; 2],
}

struct World {
    dir: TempDir,
    ids: Arc<SequentialIdGen>,
    parties: [Party; 2],
    /// Reads both journals through its own connections.
    observer: Arc<ProjectStore>,

    request: OperationRecord,
    /// The result that the owner reports, and that former owners report late.
    result: ObjectRef,
    /// Which session holds the operation, or `None` while it is in transit.
    holder: Option<Side>,
    state: OperationState,
    transfers: Vec<Transfer>,
    /// Set when an adopter's recovery marked the operation unknown.
    unknown_at_adopter: bool,

    sender: Side,
    message_id: MessageId,
    message: Message,
    /// How often each session had been reopened at the last step of the message.
    message_reopened: [usize; 2],

    /// How often each order that the test must reach has occurred.
    orders: BTreeMap<&'static str, usize>,
    /// The first wrong answer of a step. The audit runs before it is raised.
    wrong: Option<String>,
}

/// The one row that a step must add, and to which journal, if any.
type Added = Option<(Side, EventKind)>;

fn open_store(dir: &Path, ids: &Arc<SequentialIdGen>) -> Arc<ProjectStore> {
    let store = ProjectStore::open(dir, Arc::new(ModelIndexer)).unwrap();
    let clock = Arc::new(ManualClock::default());
    Arc::new(
        store
            .with_ids(Arc::<SequentialIdGen>::clone(ids))
            .with_clock(clock),
    )
}

impl World {
    /// Opens both sessions and requests the operation in A.
    fn new(start: OperationState, sender: Side) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ids = Arc::new(SequentialIdGen::new());
        let mut parties = [A, B].map(|_| {
            let store = open_store(dir.path(), &ids);
            let mut session = Session::create(SessionEnv::for_project(&store)).unwrap();
            session.start_epoch(&RequestPreamble::default()).unwrap();
            Party {
                id: session.id(),
                session: Some(session),
                store: Arc::downgrade(&store),
                reopened: 0,
                state: SessionState::default(),
                rows: Vec::new(),
            }
        });
        let first = parties[A as usize].session.as_mut().unwrap();
        let mut request = OperationRecord::requested(
            first.next_id(),
            first.id(),
            Some(first.next_id()),
            Some(first.next_id()),
            first.put_json(&"make").unwrap(),
        );
        request.anchor = OperationAnchor::Session;
        let (result, message_id) = (first.put_json(&"built").unwrap(), first.next_id());
        let mut world = Self {
            observer: open_store(dir.path(), &ids),
            dir,
            ids,
            parties,
            request,
            result,
            holder: Some(A),
            state: start,
            transfers: Vec::new(),
            unknown_at_adopter: false,
            sender,
            message_id,
            message: Message::Unsent,
            message_reopened: [0; 2],
            orders: BTreeMap::new(),
            wrong: None,
        };
        world.report(A, OperationState::Requested).unwrap();
        if start != OperationState::Requested {
            world.report(A, start).unwrap();
        }
        world.new_rows();
        for party in &mut world.parties {
            party.state = party.session.as_ref().unwrap().state().clone();
        }
        world
    }

    fn party(&self, side: Side) -> &Party {
        &self.parties[side as usize]
    }

    /// The live session, opened from disk if it is stopped.
    fn session(&mut self, side: Side) -> &mut Session {
        let party = &mut self.parties[side as usize];
        party.session.get_or_insert_with(|| {
            let store = open_store(self.dir.path(), &self.ids);
            let session = Session::open(SessionEnv::for_project(&store), party.id).unwrap();
            assert!(
                *session.state() == party.state,
                "a reopen changed the state"
            );
            party.store = Arc::downgrade(&store);
            party.reopened += 1;
            session
        })
    }

    fn stop(&mut self, side: Side) {
        let party = &mut self.parties[side as usize];
        if let Some(session) = party.session.take() {
            party.state = session.state().clone();
        }
        assert_eq!(
            party.store.strong_count(),
            0,
            "a stopped session kept its store"
        );
    }

    fn reopened(&self) -> [usize; 2] {
        self.parties.each_ref().map(|party| party.reopened)
    }

    fn settled(&self) -> bool {
        matches!(
            self.state,
            OperationState::Completed | OperationState::Cancelled
        )
    }

    fn commit(
        &mut self,
        side: Side,
        payload: Payload,
        cause: Option<EventRef>,
    ) -> Result<EventRef, SessionError> {
        let session = self.session(side);
        let mut draft = EventDraft::new(session.next_id(), ActorRef::Harness, payload);
        draft.caused_by.extend(cause);
        Ok(session.commit(vec![draft])?[0])
    }

    /// Records in one session that the operation is now in `state`.
    fn report(&mut self, side: Side, state: OperationState) -> Result<EventRef, SessionError> {
        let operation_id = self.request.id;
        let settled = OperationSettled {
            operation_id,
            result_ref: Some(self.result),
        };
        let payload = match state {
            OperationState::Requested => Payload::OperationRequested(self.request.clone()),
            OperationState::Running => Payload::OperationStarted(OperationStarted { operation_id }),
            OperationState::CancellationRequested => {
                Payload::OperationCancellationRequested(OperationCancellationRequested {
                    operation_id,
                })
            }
            OperationState::Completed => Payload::OperationCompleted(settled),
            OperationState::Failed => Payload::OperationFailed(settled),
            OperationState::Cancelled => Payload::OperationCancelled(settled),
            OperationState::Unknown => Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
                operation_id,
                reason_ref: None,
            }),
            OperationState::Transferred => Payload::OperationTransferred(OperationDisposition {
                operation_id,
                disposition: OperationDispositionKind::Transferred,
                new_owner: Some(OperationOwner::Session(self.party(side.other()).id)),
            }),
        };
        self.commit(side, payload, None)
    }

    /// Counts an order that the test must reach, if it occurred just now.
    fn count(&mut self, order: &'static str, occurred: bool) {
        *self.orders.entry(order).or_default() += usize::from(occurred);
    }

    fn expect(&mut self, holds: bool, wrong: impl FnOnce() -> String) {
        if !holds && self.wrong.is_none() {
            self.wrong = Some(wrong());
        }
    }

    fn expect_refusal(&mut self, answer: &Result<EventRef, SessionError>, refusal: &ApplyError) {
        let refused =
            matches!(answer, Err(SessionError::Refused { source, .. }) if source == refusal);
        self.expect(refused, || format!("expected {refusal:?}, not {answer:?}"));
    }

    fn act(&mut self, action: Action) {
        let before = self.parties.each_ref().map(|party| party.state.clone());
        let added = match action {
            Give => self.give(),
            Adopt => self.adopt(),
            Stop(sides) => {
                for side in sides {
                    self.stop(*side);
                }
                None
            }
            Recover(side) => self.recover(side),
            AdoptAgain => self.adopt_again(),
            LateReports => self.late_reports(),
            LateCancellation => self.late_cancellation(),
            Send => self.send(),
            Deliver => self.deliver(),
            Include => self.include(),
            Settle => self.settle(),
        };
        self.check(action, &before, added);
    }

    fn give(&mut self) -> Added {
        let from = self.holder?;
        let answer = self.report(from, OperationState::Transferred);
        if self.settled() {
            let refusal = ApplyError::OperationAlreadySettled(self.request.id);
            self.expect_refusal(&answer, &refusal);
            return None;
        }
        let transfer = OperationTransfer {
            operation: self.record(from, self.state),
            recipient: self.party(from.other()).id,
            transferred_by: answer.unwrap(),
        };
        self.holder = None;
        self.transfers.push(Transfer {
            from,
            receipt: OperationAdopted {
                transfer,
                anchor: OperationAnchor::Session,
            },
            adopted: false,
            reopened: self.reopened(),
        });
        Some((from, EventKind::OperationTransferred))
    }

    fn adopt(&mut self) -> Added {
        let transfer = self.transfers.last().filter(|t| !t.adopted)?;
        let (from, to, then) = (transfer.from, transfer.from.other(), transfer.reopened);
        // `check` compares the donor's receipt with `Transfer::receipt`.
        let receipt = self.receipt(from)?;
        let cause = receipt.transfer.transferred_by;
        self.commit(to, Payload::OperationAdopted(receipt), Some(cause))
            .unwrap();
        self.holder = Some(to);
        self.transfers.last_mut()?.adopted = true;

        let now = self.reopened();
        let was_unknown = std::mem::take(&mut self.unknown_at_adopter);
        self.count("a third transfer is adopted", self.transfers.len() >= 3);
        self.count(
            "the donor stops before the adoption, and its reopened journal gives the receipt",
            now[from as usize] > then[from as usize],
        );
        self.count(
            "the recipient reopens between the transfer and the adoption",
            now[to as usize] > then[to as usize],
        );
        self.count(
            "an adopter's recovery marks the operation unknown, and it moves again",
            was_unknown,
        );
        Some((to, EventKind::OperationAdopted))
    }

    fn adopt_again(&mut self) -> Added {
        let refusal = ApplyError::DuplicateOperation(self.request.id);
        for n in 0..self.transfers.len() {
            let transfer = &self.transfers[n];
            if !transfer.adopted {
                continue;
            }
            let (to, receipt) = (transfer.from.other(), transfer.receipt.clone());
            let cause = receipt.transfer.transferred_by;
            let answer = self.commit(to, Payload::OperationAdopted(receipt), Some(cause));
            self.expect_refusal(&answer, &refusal);
            let known = self.session(to).state().operations.has_adopted(cause);
            self.expect(known, || format!("{to:?} forgot an adoption"));

            let old = n + 1 < self.transfers.len() && !self.settled();
            self.count(
                "an old adoption arrives while its recipient owns the operation again",
                old && self.holder == Some(to),
            );
            self.count(
                "an old adoption arrives while a newer transfer is pending",
                old && self.holder.is_none(),
            );
        }
        None
    }

    fn late_reports(&mut self) -> Added {
        let refusal = ApplyError::OperationTransferred(self.request.id);
        let gave_last = self.transfers.last().map(|transfer| transfer.from);
        for side in [A, B] {
            if self.expected(side) != Some(OperationState::Transferred) {
                continue;
            }
            for state in [
                OperationState::Completed,
                OperationState::Failed,
                OperationState::Cancelled,
                OperationState::Running,
                OperationState::Unknown,
                OperationState::Transferred,
            ] {
                let answer = self.report(side, state);
                self.expect_refusal(&answer, &refusal);
            }
            if self.settled() {
                continue;
            }
            self.count(
                "the first owner reports late, after the adoption",
                side == A && self.holder == Some(B),
            );
            self.count(
                "the second owner reports late, while the operation is on its way back",
                side == B && self.holder.is_none() && gave_last == Some(B),
            );
            self.count(
                "the second owner reports late, after the operation came back",
                side == B && self.holder == Some(A),
            );
        }
        None
    }

    fn late_cancellation(&mut self) -> Added {
        let from = self.transfers.last()?.from;
        // Today the reducer accepts this one late event, and it does nothing.
        // #543 settles whether a former owner should refuse it like the
        // others, because the request is otherwise lost without an error.
        self.report(from, OperationState::CancellationRequested)
            .unwrap();
        self.count(
            "a former owner's late cancellation request changes nothing",
            !self.settled(),
        );
        Some((from, EventKind::OperationCancellationRequested))
    }

    fn recover(&mut self, side: Side) -> Added {
        self.stop(side);
        reconcile(self.session(side)).unwrap();
        self.stop(side);
        reconcile(self.session(side)).unwrap();
        let once = self.party(side).state.clone();
        let same = self.session(side).state() == &once;
        self.expect(same, || format!("{side:?} recovered the same work twice"));

        let (state, kind) = match self.expected(side)? {
            OperationState::Requested => (OperationState::Cancelled, EventKind::OperationCancelled),
            OperationState::Running | OperationState::CancellationRequested => {
                self.unknown_at_adopter = !self.transfers.is_empty();
                (OperationState::Unknown, EventKind::OperationOutcomeUnknown)
            }
            OperationState::Transferred => {
                self.count("a former owner recovers and records nothing", true);
                return None;
            }
            OperationState::Unknown
            | OperationState::Completed
            | OperationState::Failed
            | OperationState::Cancelled => return None,
        };
        self.state = state;
        Some((side, kind))
    }

    fn settle(&mut self) -> Added {
        let owner = self.holder.filter(|_| !self.settled())?;
        self.report(owner, OperationState::Completed).unwrap();
        self.state = OperationState::Completed;
        Some((owner, EventKind::OperationCompleted))
    }

    fn send(&mut self) -> Added {
        let (from, id) = (self.sender, self.message_id);
        let target = self.party(from.other()).id;
        let session = self.session(from);
        let message = sent(session, id, target, "The build is yours.", None).unwrap();
        let answer = publish(session, message, None);
        let same = answer.as_ref().ok() == session.state().outbox.get(id);
        self.expect(same, || format!("sending the message returned {answer:?}"));
        if self.message > Message::Unsent {
            return None;
        }
        self.message = Message::Sent;
        self.message_reopened = self.reopened();
        Some((from, EventKind::MessageSent))
    }

    fn deliver(&mut self) -> Added {
        let (from, to, id) = (self.sender, self.sender.other(), self.message_id);
        if self.message == Message::Unsent {
            return None;
        }
        let message = self.session(from).state().outbox.get(id)?.clone();
        let answer = receive(self.session(to), &message);
        self.expect(answer.as_ref().ok() == Some(&id), || {
            format!("delivering the message returned {answer:?}")
        });
        let (then, now) = (self.message_reopened, self.reopened());
        if self.message > Message::Sent {
            self.count(
                "the message arrives again after its recipient reopened",
                now[to as usize] > then[to as usize],
            );
            self.count(
                "the message arrives again after it entered the context",
                self.message == Message::Included,
            );
            return None;
        }
        self.message = Message::Received;
        self.message_reopened = now;
        self.count(
            "the sender stops after it sent the message, before the delivery",
            now[from as usize] > then[from as usize],
        );
        self.count(
            "the message is delivered while the operation is in transit",
            self.holder.is_none(),
        );
        Some((to, EventKind::MessageReceived))
    }

    fn include(&mut self) -> Added {
        let to = self.sender.other();
        let included = self.session(to).include_queued_messages().unwrap();
        let due = self.message == Message::Received;
        self.expect(included == due, || {
            format!("including the message returned {included}")
        });
        if !due {
            return None;
        }
        self.message = Message::Included;
        Some((to, EventKind::ContextTransitionCommitted))
    }

    /// The state that a session must record for the operation.
    fn expected(&self, side: Side) -> Option<OperationState> {
        if self.holder == Some(side) {
            return Some(self.state);
        }
        let gave = self.transfers.iter().any(|t| t.from == side);
        gave.then_some(OperationState::Transferred)
    }

    fn record(&self, side: Side, state: OperationState) -> OperationRecord {
        OperationRecord {
            session_id: self.party(side).id,
            state,
            ..self.request.clone()
        }
    }

    /// The receipt that a donor's journal holds for the other session.
    fn receipt(&mut self, side: Side) -> Option<OperationAdopted> {
        let (id, recipient) = (self.request.id, self.party(side.other()).id);
        let operations = &self.session(side).state().operations;
        operations.adoption_for(id, recipient, OperationAnchor::Session)
    }

    /// Reads both journals from disk and returns what was added to them.
    fn new_rows(&mut self) -> Vec<(Side, EventKind)> {
        let mut added = Vec::new();
        for side in [A, B] {
            let party = &mut self.parties[side as usize];
            let rows = self.observer.read_events(&party.id, Seq::ZERO).unwrap();
            assert!(
                rows.starts_with(&party.rows),
                "old rows of {side:?} changed"
            );
            let new = &rows[party.rows.len()..];
            added.extend(new.iter().map(|row| (side, row.kind.clone())));
            party.rows = rows;
        }
        added
    }

    /// Checks the journals, then the answers of the step, then the state of
    /// each open session.
    fn check(&mut self, action: Action, before: &[SessionState; 2], expected: Added) {
        let added = self.new_rows();
        let found = audit(self.parties.each_ref().map(|party| &party.rows[..]))
            .unwrap_or_else(|error| panic!("after {action:?}: {error}"));
        assert_eq!(
            added,
            Vec::from_iter(expected),
            "the rows that {action:?} added"
        );
        assert_eq!(self.wrong, None, "after {action:?}");
        let facts = Facts {
            owners: Vec::from_iter(self.holder.filter(|_| !self.settled())),
            pending: usize::from(self.holder.is_none()),
            settled: usize::from(self.settled()),
            message: self.message,
        };
        assert_eq!(found, facts, "after {action:?}");

        for side in [A, B] {
            let Some(session) = &self.party(side).session else {
                continue;
            };
            let (now, before) = (session.state().clone(), &before[side as usize]);
            if added.iter().all(|(at, _)| *at != side) {
                assert!(now == *before, "{action:?} changed {side:?} without a row");
            }
            if action != Include {
                let same = now.context == before.context
                    && now.head_revision_id == before.head_revision_id
                    && now.attempts == before.attempts;
                assert!(same, "{action:?} changed the context of {side:?}");
            }
            let record = now.operations.get(self.request.id);
            let expected = self.expected(side).map(|state| OperationRecord {
                result_ref: match state {
                    OperationState::Completed => Some(self.result),
                    // Recovery stores its own explanation.
                    OperationState::Cancelled => record.and_then(|record| record.result_ref),
                    _ => None,
                },
                ..self.record(side, state)
            });
            assert_eq!(record, expected.as_ref(), "{side:?} after {action:?}");
            self.parties[side as usize].state = now;

            // A former owner keeps its last receipt, so that the recipient
            // can ask again. The owner must not offer one from an earlier turn.
            let last = self.transfers.iter().rfind(|t| t.from == side);
            let due = last.filter(|_| self.holder != Some(side));
            let due = due.map(|transfer| transfer.receipt.clone());
            assert_eq!(self.receipt(side), due, "{side:?} after {action:?}");
        }
    }
}

/// Runs one history to its end and returns the orders that occurred.
fn run(history: &History) -> BTreeMap<&'static str, usize> {
    let mut world = World::new(history.start, history.sender);
    for action in &history.actions {
        world.act(*action);
    }
    let waits = world.holder.is_none();
    world.count(
        "a transfer waits until both sessions restart at the end",
        waits,
    );
    for action in DRAIN {
        world.act(action);
    }
    assert!(world.settled() && world.message == Message::Included);
    for side in [A, B] {
        let mut replay = JournalCheck::default();
        for row in world.party(side).rows.clone() {
            replay.observe(row).unwrap();
        }
        let same = world.session(side).state() == replay.state();
        assert!(same, "{side:?} differs from its replayed journal");
        let digest = *world.result.as_digest();
        let result = world.session(side).store().get(&digest).unwrap();
        assert_eq!(result.bytes, br#""built""#);
    }
    world.orders
}

/// The tests run few histories, because each one calls `fsync` about a hundred
/// times, and that is slow on macOS.
fn cases(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        max_shrink_iters: 500,
        // Turn a failure into a plain test that runs a literal `History`.
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(cases(4))]
    #[test]
    fn one_owner_and_one_delivery_across_stops(history in histories()) {
        run(&history);
    }
}

/// `operation_transfers.rs` in `verona-model` reaches none of these orders,
/// or reaches them only by replaying rows in memory.
#[test]
fn generated_histories_reach_the_required_orders() {
    // A fixed seed, so that no run misses an order by chance.
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let total = RefCell::new(BTreeMap::new());
    TestRunner::new_with_rng(cases(16), rng)
        .run(&histories(), |history| {
            for (order, count) in run(&history) {
                *total.borrow_mut().entry(order).or_insert(0) += count;
            }
            Ok(())
        })
        .unwrap();
    let total = total.into_inner();
    assert!(
        total.len() == 16 && total.values().all(|count| *count > 0),
        "change the weights in `histories` until each order occurs: {total:#?}"
    );
}
