//! Which combinations of features a history has reached (#534).
//!
//! A combination counts from what the reducer committed or refused, never
//! from the action that was asked for: most actions do nothing when the
//! history does not allow them.
use std::collections::BTreeSet;

use verona_model::{
    apply::Payload,
    capability::active,
    control::GrantScope,
    cut,
    entry::{CapabilityAction, EntryBody},
    id::{AttemptId, EpochId, ObjectRef, ScopeId},
    invocation::InvocationProgress,
    rebuild::Style,
    state::SessionState,
    transition::{ContextTransition, TransitionOperation},
};

use super::actions::{command_template, delivered};

/// Features that meet in one history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Combination {
    /// A finish closes two or more attempts after a rebuild.
    NestedFinishAfterRebuild,
    /// An unwind closes a command's attempt that has a grant and a manual.
    UnwindClosesCommand,
    /// A command's attempt is retried.
    CommandRetried,
    /// A handoff continues a command's attempt that has a grant and an
    /// outstanding operation.
    CommandContinued,
    /// A command is invoked again.
    SameCommandTwice,
    /// A rewind closes an attempt with an outstanding operation.
    RewindClosesChildWithOperation,
    /// A rewind takes back the removal of a manual.
    RewindRestoresManual,
    /// A manual that left with its region is loaded again.
    ManualLoadedAgain,
    /// A selective rebuild copies a protocol group and a manual under two or
    /// more open attempts.
    NestedCopyWithPairAndManual,
    /// A rebuild drops a message that was handled.
    HandledMessageDropped,
    /// An output arrives for an input from an earlier epoch.
    LateOutputFromEarlierEpoch,
    /// A message received before a rebuild is refused when it arrives again.
    DuplicateAfterRebuild,
}

use Combination::{
    CommandContinued, CommandRetried, DuplicateAfterRebuild, HandledMessageDropped,
    LateOutputFromEarlierEpoch, ManualLoadedAgain, NestedCopyWithPairAndManual,
    NestedFinishAfterRebuild, RewindClosesChildWithOperation, RewindRestoresManual,
    SameCommandTwice, UnwindClosesCommand,
};

const ALL: [Combination; 12] = [
    NestedFinishAfterRebuild,
    UnwindClosesCommand,
    CommandRetried,
    CommandContinued,
    SameCommandTwice,
    RewindClosesChildWithOperation,
    RewindRestoresManual,
    ManualLoadedAgain,
    NestedCopyWithPairAndManual,
    HandledMessageDropped,
    LateOutputFromEarlierEpoch,
    DuplicateAfterRebuild,
];

/// The combinations seen in one history, or in several.
#[derive(Default)]
pub(super) struct Coverage {
    seen: BTreeSet<Combination>,
    first_epoch: Option<EpochId>,
    /// Manuals that left with a finish or an unwind and are not back yet.
    lost: BTreeSet<ObjectRef>,
}

impl Coverage {
    /// Starts another history and keeps what the earlier ones reached.
    pub(super) fn next_history(&mut self) {
        self.first_epoch = None;
        self.lost.clear();
    }

    pub(super) fn missing(&self) -> Vec<Combination> {
        let missing = |c: &Combination| !self.seen.contains(c);
        ALL.into_iter().filter(missing).collect()
    }

    pub(super) fn saw(&mut self, combination: Combination) {
        self.seen.insert(combination);
    }

    fn saw_if(&mut self, reached: bool, combination: Combination) {
        if reached {
            self.saw(combination);
        }
    }

    /// Adds what one committed event reached. The caller has checked it.
    pub(super) fn record(&mut self, before: &SessionState, after: &SessionState, event: &Payload) {
        let epoch = before.epoch_id.unwrap();
        self.first_epoch.get_or_insert(epoch);
        match event {
            Payload::InvocationCompleted(progress) => {
                let record = after.invocations.get(progress.invocation_id).unwrap();
                self.saw_if(
                    matches!(progress.progress, InvocationProgress::OutputReceived { .. })
                        && record.input.epoch_id != epoch,
                    LateOutputFromEarlierEpoch,
                );
            }
            Payload::ContextTransitionCommitted(t) => {
                self.lifecycle(before, after, t);
                self.manuals(before, after, t);
                self.rebuild(before, after, t);
            }
            _ => {}
        }
    }

    fn lifecycle(&mut self, before: &SessionState, after: &SessionState, t: &ContextTransition) {
        let of_command = |scope: ScopeId| {
            after.scopes.get(scope).unwrap().template_ref() == Some(command_template())
        };
        let command =
            |attempt: AttemptId| of_command(after.attempts.get(attempt).unwrap().scope_id);
        match t.operation {
            TransitionOperation::Enter => {
                let earlier = before.attempts.attempts().any(|a| {
                    a.retry_of.is_none() && a.continues.is_none() && of_command(a.scope_id)
                });
                self.saw_if(
                    of_command(t.opened[0].scope_id) && earlier,
                    SameCommandTwice,
                );
            }
            TransitionOperation::Finish => self.saw_if(
                t.closed.len() >= 2 && Some(t.revision.epoch_id) != self.first_epoch,
                NestedFinishAfterRebuild,
            ),
            TransitionOperation::Unwind => self.saw_if(
                t.unwind_steps.iter().any(|step| {
                    command(step.attempt_id)
                        && !step.released.grants.is_empty()
                        && !step.released.capabilities.is_empty()
                }),
                UnwindClosesCommand,
            ),
            TransitionOperation::Retry => {
                self.saw_if(of_command(t.opened[0].scope_id), CommandRetried);
            }
            TransitionOperation::Rewind => self.saw_if(
                t.closed.iter().any(|c| !c.operations.is_empty()),
                RewindClosesChildWithOperation,
            ),
            TransitionOperation::Rebuild => self.saw_if(
                t.closed.iter().any(|c| {
                    let granted = GrantScope::Attempt {
                        attempt_id: c.attempt_id,
                    };
                    command(c.attempt_id)
                        && !c.operations.is_empty()
                        && before.grants.active().any(|g| g.scope == granted)
                }),
                CommandContinued,
            ),
            _ => {}
        }
    }

    fn manuals(&mut self, before: &SessionState, after: &SessionState, t: &ContextTransition) {
        let [had, has] = [before, after].map(|state| active(state.context.head().unwrap()));
        let gained: BTreeSet<_> = has.difference(&had).copied().collect();
        match t.operation {
            TransitionOperation::Rewind => {
                self.saw_if(!gained.is_empty(), RewindRestoresManual);
            }
            TransitionOperation::Finish | TransitionOperation::Unwind => {
                self.lost.extend(had.difference(&has));
            }
            TransitionOperation::LoadCapability | TransitionOperation::Enter => {
                self.saw_if(!gained.is_disjoint(&self.lost), ManualLoadedAgain);
            }
            _ => {}
        }
        self.lost.retain(|manual| !gained.contains(manual));
    }

    fn rebuild(&mut self, before: &SessionState, after: &SessionState, t: &ContextTransition) {
        let Some(rebuild) = &t.rebuild else { return };
        let depth = after.context.stack().unwrap().len();
        let loads = |body: &EntryBody| {
            matches!(
                body,
                EntryBody::Capability {
                    action: CapabilityAction::Add,
                    ..
                }
            )
        };
        self.saw_if(
            rebuild.style == Style::Selective
                && depth >= 2
                && t.entries.iter().any(|e| cut::protocol_group(e).is_some())
                && t.entries.iter().any(|e| loads(&e.body)),
            NestedCopyWithPairAndManual,
        );
        let old = before.context.tree().unwrap();
        self.saw_if(
            rebuild
                .dropped
                .iter()
                .any(|d| old.get(d.entry.entry_id).and_then(delivered).is_some()),
            HandledMessageDropped,
        );
    }
}
