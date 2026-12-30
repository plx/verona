//! Retention classes and carry-set validation (spec 4.6). Owned by #94.
//!
//! Most entries belong to the work around them and leave the context with
//! their region. Some must not: a user's correction that landed inside a
//! scope, or a notice about an operation an ancestor owns. The
//! [`Retention`] of an entry says which:
//!
//! - `region` leaves with its region.
//! - `anchored` stays while its anchor is open. The anchor is the session or
//!   an attempt.
//! - `rederivable` may leave, and is added again when its trigger fires.
//!
//! Every transition that removes entries from the live context has a carry
//! set: copies of removed entries, appended after the cut. [`check_carry`]
//! enforces invariant 9:
//!
//! > No anchored entry leaves the live context while its anchor is open,
//! > unless the transition carries a copy of it or records a disposition for
//! > it (answered, incorporated, superseded, or dismissed).
//!
//! An anchor is open when it is the session, or an attempt that is still
//! open after the transition. So an entry anchored to an attempt leaves
//! freely once that attempt is closed, including when the same transition
//! closes it.
//!
//! A carried copy records what it was copied from in `derived_from`, which is
//! how the check finds it (invariant 7).
//!
//! [`Retention`]: crate::entry::Retention

use std::collections::HashSet;

use crate::cut::LegalCut;
use crate::entry::{Anchor, ContextEntry, Retention};
use crate::id::{EntryId, ObjectRef};
use crate::tree::{AttemptStack, Path};

/// Whether an anchor is open after a transition whose produced path derives
/// `open_after`. The session is always open within it.
#[must_use]
pub fn anchor_open(anchor: Anchor, open_after: &AttemptStack) -> bool {
    match anchor {
        Anchor::Session => true,
        Anchor::Attempt(attempt_id) => open_after.is_open(attempt_id),
    }
}

/// Checks a transition's carry set (spec 4.6, invariant 9).
///
/// - `removed` are the entries that leave the live context.
/// - `added` are the entries the transition adds, which include its carry
///   set. A carried copy lists the removed entry in `derived_from`.
/// - `open_after` is the stack derived from the produced path: the attempts
///   that are open after the transition.
/// - `disposed` are the removed entries the transition records a disposition
///   for.
///
/// # Errors
///
/// Returns every removed anchored entry whose anchor stays open and that is
/// neither carried nor given a disposition.
pub fn check_carry<'a>(
    removed: impl IntoIterator<Item = &'a ContextEntry>,
    added: &[ContextEntry],
    open_after: &AttemptStack,
    disposed: &[EntryId],
) -> Result<(), CarryError> {
    let carried: HashSet<EntryId> = added
        .iter()
        .flat_map(|entry| entry.base.derived_from.iter())
        .map(|source| source.entry_id)
        .collect();
    let uncarried: Vec<Uncarried> = removed
        .into_iter()
        .filter_map(|entry| {
            let anchor = entry.base.retention.anchor()?;
            let kept = !anchor_open(anchor, open_after)
                || carried.contains(&entry.id())
                || disposed.contains(&entry.id());
            (!kept).then_some(Uncarried {
                entry: entry.id(),
                anchor,
            })
        })
        .collect();
    if uncarried.is_empty() {
        Ok(())
    } else {
        Err(CarryError { uncarried })
    }
}

impl LegalCut {
    /// Checks this cut's carry set against the entries it removes, with the
    /// attempts its produced path leaves open (spec 4.6). `disposed` are the
    /// removed entries the transition records a disposition for.
    ///
    /// # Errors
    ///
    /// See [`check_carry`].
    pub fn check_carry(&self, disposed: &[EntryId]) -> Result<(), CarryError> {
        check_carry(self.removed(), self.added(), self.stack(), disposed)
    }
}

/// Whether a rederivable entry with this trigger is already present in the
/// live context (spec 4.6).
///
/// The test is against the live path, never against session history.
/// Otherwise guidance that had been folded away would count as still in
/// effect.
#[must_use]
pub fn rederivable_present(live: &Path, trigger: &ObjectRef) -> bool {
    live.iter_rev().any(|entry| {
        matches!(&entry.base.retention, Retention::Rederivable { trigger_ref } if trigger_ref == trigger)
    })
}

/// An anchored entry that would leave the live context while its anchor is
/// open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Uncarried {
    /// The entry.
    pub entry: EntryId,
    /// Its anchor, which stays open.
    pub anchor: Anchor,
}

/// A transition would drop anchored entries without carrying them or
/// recording a disposition (invariant 9).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{} anchored entries would leave the live context uncarried", .uncarried.len())]
pub struct CarryError {
    /// The entries, in context order.
    pub uncarried: Vec<Uncarried>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cut::CutError;
    use crate::tree::EntryTree;
    use crate::tree::test_support::{Builder, CallAndResult, link};

    fn grow(tree: &mut EntryTree, from: &Path, entries: Vec<ContextEntry>) -> Path {
        let entries = link(entries, from.head_id());
        tree.extend(from, entries).unwrap()
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "setup failures panic, so they are not mistaken for the error under test"
    )]
    fn finish(
        tree: &EntryTree,
        live: &Path,
        added: Vec<ContextEntry>,
    ) -> Result<LegalCut, CutError> {
        let after = live.stack().unwrap().top().unwrap().resume_point;
        LegalCut::validate(tree, live, after, link(added, after), &CallAndResult)
    }

    #[test]
    fn a_user_message_inside_a_scope_outlives_it() {
        // Spec 4.6: "do not touch the tests" lands in the scope's region and
        // must outlive the scope.
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let a = b.attempt();
        let message = b.content(Retention::SESSION, None);
        let message_id = message.id();
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![b.work(), b.open(a), b.work(), message.clone(), b.work()],
        );

        let dropped = finish(&tree, &live, vec![b.result(a)]).unwrap();
        assert_eq!(
            dropped.check_carry(&[]),
            Err(CarryError {
                uncarried: vec![Uncarried {
                    entry: message_id,
                    anchor: Anchor::Session
                }]
            })
        );
        assert_eq!(
            dropped.check_carry(&[message_id]),
            Ok(()),
            "a disposition settles it"
        );

        let carried = finish(&tree, &live, vec![b.result(a), b.copy(&message)]).unwrap();
        assert_eq!(carried.check_carry(&[]), Ok(()));
        let next = tree.cut_and_extend(carried).unwrap();
        let copy = next.head().unwrap();
        assert_eq!(copy.base.derived_from[0].entry_id, message_id);
    }

    #[test]
    fn an_entry_anchored_to_an_attempt_lives_as_long_as_the_attempt() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (outer, inner) = (b.attempt(), b.attempt());
        let for_outer = b.content(Retention::anchored_to(outer), None);
        let for_outer_id = for_outer.id();
        let for_inner = b.content(Retention::anchored_to(inner), None);
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![b.open(outer), b.open(inner), for_outer, for_inner],
        );

        // Finishing the inner attempt closes it, so its own entry leaves
        // freely, while the outer attempt's notice must be carried.
        let finish_inner = finish(&tree, &live, vec![b.result(inner)]).unwrap();
        assert_eq!(
            finish_inner.check_carry(&[]).unwrap_err().uncarried,
            [Uncarried {
                entry: for_outer_id,
                anchor: Anchor::Attempt(outer)
            }]
        );

        // Closing both in one transition lets both go.
        let both = LegalCut::validate(
            &tree,
            &live,
            None,
            link(vec![b.result(outer)], None),
            &CallAndResult,
        )
        .unwrap();
        assert!(both.stack().is_empty());
        assert_eq!(both.check_carry(&[]), Ok(()));
    }

    #[test]
    fn region_and_rederivable_entries_leave_freely() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let a = b.attempt();
        let trigger = ObjectRef::of(b"rules for *.rs");
        let guidance = b.content(
            Retention::Rederivable {
                trigger_ref: trigger,
            },
            None,
        );
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![b.open(a), b.work(), guidance],
        );
        assert!(rederivable_present(&live, &trigger));
        let folded = finish(&tree, &live, vec![b.result(a)]).unwrap();
        assert_eq!(folded.check_carry(&[]), Ok(()));
        let next = tree.cut_and_extend(folded).unwrap();
        // "Already present" is tested against the live path, not history.
        assert!(!rederivable_present(&next, &trigger));
        assert!(rederivable_present(&live, &trigger));
        assert!(!rederivable_present(&live, &ObjectRef::of(b"other")));
    }

    #[test]
    fn check_carry_works_on_any_removed_set() {
        // A rebuild into a new epoch removes everything; the same check
        // applies to it.
        let b = Builder::new();
        let message = b.content(Retention::SESSION, None);
        let removed = [message.clone(), b.work()];
        let open = AttemptStack::default();
        assert!(check_carry(&removed, &[], &open, &[]).is_err());
        assert_eq!(
            check_carry(&removed, &[b.copy(&message)], &open, &[]),
            Ok(())
        );
    }
}
