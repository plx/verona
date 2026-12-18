//! Legal cuts: the only way to keep an ancestor of the head and extend from
//! it (spec 4.4, 4.5, 5.4). Owned by #94.
//!
//! A cut-and-extend transition keeps the path up to a cut point, drops what
//! came after, and adds new entries. [`LegalCut::validate`] judges whether
//! that is allowed, and [`LegalCut`] is the proof that it was judged: its
//! constructor is private, so no code path can cut at an unchecked position
//! (spec 19). [`EntryTree::cut_and_extend`] takes one.
//!
//! Legality is judged on the sequence the transition produces, not on the
//! cut alone (spec 4.4). A cut may fall inside a protocol group when the
//! added entries complete that group. The common case is a scope entered
//! through a tool call (spec 13.2). While the scope is open, its opening
//! acknowledgment answers the call; a finish or unwind cuts back to the
//! resume point, just after the call, and removes the acknowledgment, and
//! the result entry it adds answers the call instead. A retry adds a fresh
//! marker and acknowledgment, which answer it the same way.
//!
//! ```text
//! While open:    ..., call(enter), open(A), ack(A), work(A)
//! After finish:  ..., call(enter), result(A)
//! After retry:   ..., call(enter), open(A'), ack(A'), work(A')
//! ```
//!
//! The validator checks three things:
//!
//! - **Protocol groups.** A cut must not leave a group divided or
//!   unanswered. Every group with a member before the cut must be complete
//!   in the produced sequence if it had members after the cut, or if it was
//!   complete before the cut. The second case covers an answer that is not
//!   itself a group member, such as the scope result that answers an
//!   entering call. What "complete" means is the provider's business, so
//!   the caller supplies it through [`ProtocolRules`]. Legality is defined
//!   on protocol groups, so it does not depend on which adapter is active.
//! - **Provider-bound content.** A copy never replays bound content, so a
//!   copy must not stand in an open tool round: an added copy that belongs to
//!   a protocol group requires that group to be complete in the produced
//!   sequence (spec 4.5). The tree keeps `epoch_id` and `derived_from`
//!   intact, and the adapter applies the replay rule from those two fields.
//! - **Open-scope markers.** The stack derived from the retained path must
//!   be a prefix of the live stack, so a cut never brings back a closed
//!   attempt (spec 5.4). The produced path's markers must derive a stack too.
//!
//! Which legal cuts the harness offers the model, and the handles for them,
//! are policy and are not decided here (spec 4.4).
//!
//! [`LegalCut`] cannot be built outside the validator:
//!
//! ```compile_fail,E0451
//! use verona_model::cut::LegalCut;
//! # fn legal_cut() -> LegalCut { unimplemented!() }
//!
//! let cut = LegalCut { from: todo!(), basis: todo!(), added: vec![], stack: todo!() };
//! ```
//!
//! The same code with the struct literal replaced by a call that returns a
//! cut compiles, so the example above fails only at the literal:
//!
//! ```no_run
//! use verona_model::cut::LegalCut;
//! # fn legal_cut() -> LegalCut { unimplemented!() }
//!
//! let cut = legal_cut();
//! ```
//!
//! [`EntryTree::cut_and_extend`]: crate::tree::EntryTree::cut_and_extend

use std::collections::{HashMap, HashSet};

use crate::entry::{ContextEntry, EntryBody};
use crate::id::{AttemptId, EntryId, ProtocolGroupId};
use crate::tree::{AttemptStack, EntryTree, Path, StackError, TreeError};

/// The provider's rule for when a protocol group is complete (spec 4.4).
///
/// A protocol group is a set of entries that a provider requires to appear
/// together, such as a model response's tool calls and their results. The
/// validator asks about each group a cut would otherwise leave divided, and
/// each group an added copy belongs to.
pub trait ProtocolRules {
    /// Resolves anything the protocol judgments need to read about this
    /// sequence. The validator checks both sides of a cut before using
    /// completeness to decide which groups must survive. In-memory rules
    /// that can always inspect their entries need no preparation.
    ///
    /// # Errors
    ///
    /// Returns an error when a reliable judgment is impossible, e.g. a
    /// referenced item cannot be read. An incomplete group is a separate
    /// outcome reported by [`Self::group_complete`].
    fn check_sequence(&self, _sequence: &[&ContextEntry]) -> Result<(), CutError> {
        Ok(())
    }

    /// Verify a complete new epoch, including native results with no group annotation
    /// and the positions of acknowledgments for scope calls that remain live.
    ///
    /// # Errors
    /// Returns the provider's first invalid placement or an unreadable input.
    fn check_rebuild(&self, sequence: &[&ContextEntry]) -> Result<(), CutError> {
        self.check_sequence(sequence)
    }

    /// Whether `group` is complete in `sequence`, the whole context a
    /// transition would produce, from the root to the new head.
    ///
    /// The group's members are the content entries in `sequence` whose
    /// `protocol_group_id` is `group`, such as a call and its results, or an
    /// entering call and its scope's opening acknowledgment. The rule may
    /// also look at other entries: a `scope_result` answers the tool call
    /// that entered its scope (spec 13.2), and has no group of its own.
    fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool;
}

/// The protocol group a content entry belongs to, if any.
#[must_use]
pub fn protocol_group(entry: &ContextEntry) -> Option<ProtocolGroupId> {
    match entry.body {
        EntryBody::Content {
            protocol_group_id, ..
        } => protocol_group_id,
        EntryBody::Capability { .. }
        | EntryBody::ScopeOpen { .. }
        | EntryBody::ScopeSuccession { .. }
        | EntryBody::ScopeResult { .. } => None,
    }
}

/// A cut-and-extend transition that the validator has judged legal, not yet
/// applied (spec 4.4).
///
/// It holds the path the transition starts from, the retained basis, and the
/// entries to add after the basis. Only [`LegalCut::validate`] makes one, and
/// [`EntryTree::cut_and_extend`] applies it.
///
/// [`EntryTree::cut_and_extend`]: crate::tree::EntryTree::cut_and_extend
#[derive(Debug)]
pub struct LegalCut {
    from: Path,
    basis: Path,
    added: Vec<ContextEntry>,
    stack: AttemptStack,
}

impl LegalCut {
    /// Judges whether cutting `from` after `after` and adding `added` is
    /// legal, and returns the cut if it is.
    ///
    /// `after` is the last entry kept; `None` keeps nothing. `from` is the
    /// live path, and must be a path through `tree`. `added` may be empty: a
    /// rewind with nothing to carry adds nothing.
    ///
    /// # Errors
    ///
    /// See [`CutError`]. Every error names the first problem found.
    pub fn validate<R: ProtocolRules + ?Sized>(
        tree: &EntryTree,
        from: &Path,
        after: Option<EntryId>,
        added: Vec<ContextEntry>,
        rules: &R,
    ) -> Result<Self, CutError> {
        if !tree.holds(from) {
            return Err(TreeError::ForeignPath.into());
        }
        let basis = from
            .prefix_through(after)
            .ok_or(CutError::NotOnPath { after })?;
        tree.check_added(&basis, &added)?;

        // Open-scope markers (spec 4.7, 5.4).
        let live = from.stack()?;
        let mut stack = basis.stack()?;
        if !stack.is_prefix_of(&live) {
            return Err(CutError::ReactivatesAttempt {
                retained: stack.attempt_ids(),
                live: live.attempt_ids(),
            });
        }
        for entry in &added {
            stack.apply(entry).map_err(TreeError::from)?;
        }

        // Protocol groups, judged on the produced sequence (spec 4.4).
        let retained = basis.entries();
        let removed = from.after(&basis).unwrap_or_default();
        let removed_groups: HashSet<_> = removed.iter().filter_map(|e| protocol_group(e)).collect();
        // A retained group must be complete afterward if the cut removes one
        // of its members, or if it was complete before the cut: what answered
        // it may be an entry outside the group, such as a scope result.
        let old_sequence = if removed.is_empty() {
            Vec::new()
        } else {
            from.entries()
        };
        let sequence: Vec<&ContextEntry> = retained.iter().copied().chain(&added).collect();
        rules.check_sequence(&old_sequence)?;
        rules.check_sequence(&sequence)?;
        let mut divided = Vec::new();
        let mut seen = HashSet::new();
        for group in retained.iter().filter_map(|e| protocol_group(e)) {
            if !seen.insert(group) {
                continue;
            }
            if removed_groups.contains(&group)
                || (!removed.is_empty() && rules.group_complete(group, &old_sequence))
            {
                divided.push(group);
            }
        }
        let mut complete = HashMap::new();
        let mut is_complete = |group| {
            *complete
                .entry(group)
                .or_insert_with(|| rules.group_complete(group, &sequence))
        };
        for group in divided {
            if !is_complete(group) {
                return Err(CutError::DividesProtocolGroup { group });
            }
        }

        // Provider-bound content: a copy never stands in an open round (4.5).
        for entry in added.iter().filter(|entry| entry.base.is_copy()) {
            if let Some(group) = protocol_group(entry)
                && !is_complete(group)
            {
                return Err(CutError::CopyInOpenGroup {
                    entry: entry.id(),
                    group,
                });
            }
        }

        Ok(Self {
            from: from.clone(),
            basis,
            added,
            stack,
        })
    }

    /// The live path the cut starts from.
    #[must_use]
    pub const fn from(&self) -> &Path {
        &self.from
    }

    /// The retained path: everything up to and including the cut point.
    #[must_use]
    pub const fn basis(&self) -> &Path {
        &self.basis
    }

    /// The last retained entry, or `None` when nothing is retained. This is
    /// the revision's `basis` (spec 5.1).
    #[must_use]
    pub fn after(&self) -> Option<EntryId> {
        self.basis.head_id()
    }

    /// The entries the transition adds after the basis, in order.
    #[must_use]
    pub fn added(&self) -> &[ContextEntry] {
        &self.added
    }

    /// The entries the cut removes from the live context, in order.
    #[must_use]
    pub fn removed(&self) -> Vec<&ContextEntry> {
        self.from.after(&self.basis).unwrap_or_default()
    }

    /// The attempt stack derived from the path the transition produces.
    /// Its attempts are the ones open after the transition (invariant 10).
    #[must_use]
    pub const fn stack(&self) -> &AttemptStack {
        &self.stack
    }

    /// Splits the cut for the tree to apply.
    pub(crate) fn into_parts(self) -> (Path, Path, Vec<ContextEntry>) {
        (self.from, self.basis, self.added)
    }
}

/// Why a cut is not legal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CutError {
    /// A required input to the provider's protocol check was unavailable.
    #[error("cannot check protocol at entry {entry}: {reason}")]
    ProtocolInput {
        /// The entry the rules could not read.
        entry: EntryId,
        /// Why the content could not be resolved.
        reason: String,
    },
    /// The cut point is not on the live path.
    #[error("the cut point {after:?} is not on the live path")]
    NotOnPath {
        /// The requested cut point.
        after: Option<EntryId>,
    },
    /// The added entries cannot follow the cut point, or the path is not
    /// this tree's.
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// The stack derived from the retained path is not a prefix of the live
    /// stack, so the cut would reopen a closed attempt (spec 5.4). This is
    /// the case of a cut before the succession marker of an attempt that is
    /// meant to stay open.
    #[error("the retained stack {retained:?} is not a prefix of the live stack {live:?}")]
    ReactivatesAttempt {
        /// The attempts the retained path's markers leave open.
        retained: Vec<AttemptId>,
        /// The live attempts.
        live: Vec<AttemptId>,
    },
    /// The cut leaves a protocol group divided or unanswered: it has a
    /// member before the cut and either had members after it or was
    /// complete, and the produced sequence does not complete it (spec 4.4).
    #[error("the cut divides protocol group {group}")]
    DividesProtocolGroup {
        /// The divided group.
        group: ProtocolGroupId,
    },
    /// An added copy belongs to a protocol group that is open in the produced
    /// sequence. A copy replays no provider-bound content, so it must not
    /// stand in for an entry whose tool round is still open (spec 4.5).
    #[error("copy {entry} stands in open protocol group {group}")]
    CopyInOpenGroup {
        /// The copy.
        entry: EntryId,
        /// Its group.
        group: ProtocolGroupId,
    },
}

impl From<StackError> for CutError {
    fn from(error: StackError) -> Self {
        Self::Tree(TreeError::Stack(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::Retention;
    use crate::tree::test_support::{Builder, CallAndResult, link};

    fn grow(tree: &mut EntryTree, from: &Path, entries: Vec<ContextEntry>) -> Path {
        let entries = link(entries, from.head_id());
        tree.extend(from, entries).unwrap()
    }

    fn cut(
        tree: &EntryTree,
        from: &Path,
        after: Option<EntryId>,
        added: Vec<ContextEntry>,
    ) -> Result<LegalCut, CutError> {
        LegalCut::validate(tree, from, after, link(added, after), &CallAndResult)
    }

    #[test]
    fn finishing_a_scope_entered_by_a_tool_call_is_legal() {
        // The call stays open while the scope runs, and the scope's result
        // completes it (spec 4.4, 13.2).
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (g, a) = (b.group(), b.attempt());
        let call = b.content(Retention::Region, Some(g));
        let call_id = call.id();
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![b.work(), call, b.open(a), b.work()],
        );
        assert_eq!(
            live.stack().unwrap().top().unwrap().resume_point,
            Some(call_id)
        );

        let result = b.result(a);
        let legal = cut(&tree, &live, Some(call_id), vec![result]).unwrap();
        assert!(legal.stack().is_empty());
        assert_eq!(legal.removed().len(), 2);
        let next = tree.cut_and_extend(legal).unwrap();
        assert_eq!(next.len(), 3);
        assert_eq!(next.parent().head_id(), Some(call_id));
        assert_eq!(live.len(), 4, "the old path is untouched");
    }

    #[test]
    fn a_cut_inside_a_group_is_legal_only_when_the_added_entries_complete_it() {
        // Spec 13.2: the opening acknowledgment answers the entering call
        // while the scope is open.
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (g, a, retry) = (b.group(), b.attempt(), b.attempt());
        let call = b.content(Retention::Region, Some(g));
        let call_id = call.id();
        let open = b.open(a);
        let open_id = open.id();
        let ack = b.content(Retention::Region, Some(g));
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![call, open, ack, b.work()],
        );

        // Dropping the acknowledgment and adding nothing leaves the call
        // unanswered, whether the marker goes too or stays.
        assert_eq!(
            cut(&tree, &live, Some(call_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
        assert_eq!(
            cut(&tree, &live, Some(open_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
        // A finish: the result entry answers the call.
        assert!(cut(&tree, &live, Some(call_id), vec![b.result(a)]).is_ok());
        // A retry: a fresh marker and acknowledgment answer it.
        let fresh_ack = b.content(Retention::Region, Some(g));
        let retried = cut(&tree, &live, Some(call_id), vec![b.open(retry), fresh_ack]).unwrap();
        assert_eq!(retried.stack().attempt_ids(), [retry]);
        // A rewind within the attempt that keeps the acknowledgment is fine.
        let ack_id = live.parent().head_id();
        assert!(cut(&tree, &live, ack_id, vec![]).is_ok());
    }

    #[test]
    fn a_cut_never_removes_the_result_that_answers_a_call() {
        // After a finish, the scope result answers the entering call but is
        // not a member of its group. Cutting it away leaves the call
        // unanswered.
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (g, a) = (b.group(), b.attempt());
        let call = b.content(Retention::Region, Some(g));
        let call_id = call.id();
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![call, b.result(a), b.work()],
        );
        assert_eq!(
            cut(&tree, &live, Some(call_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
        assert!(cut(&tree, &live, live.parent().head_id(), vec![]).is_ok());
        assert!(cut(&tree, &live, None, vec![]).is_ok());
    }

    #[test]
    fn a_cut_after_a_completed_round_or_before_it_divides_nothing() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let g = b.group();
        let user = b.content(Retention::SESSION, None);
        let user_id = user.id();
        let result = b.content(Retention::Region, Some(g));
        let result_id = result.id();
        let live = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![
                user,
                b.content(Retention::Region, Some(g)),
                result,
                b.work(),
            ],
        );
        assert!(cut(&tree, &live, Some(result_id), vec![]).is_ok());
        assert!(cut(&tree, &live, Some(user_id), vec![]).is_ok());
        assert!(cut(&tree, &live, None, vec![]).is_ok());
    }

    #[test]
    fn a_copy_never_stands_in_an_open_tool_round() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let g = b.group();
        let user = b.content(Retention::SESSION, None);
        let user_id = user.id();
        let call = b.content(Retention::Region, Some(g));
        let live = grow(&mut tree, &Path::empty(b.epoch), vec![user, call.clone()]);
        let copy = b.copy(&call);
        let copy_id = copy.id();
        assert_eq!(
            cut(&tree, &live, Some(user_id), vec![copy]).unwrap_err(),
            CutError::CopyInOpenGroup {
                entry: copy_id,
                group: g
            }
        );
    }

    #[test]
    fn a_cut_never_brings_back_a_superseded_attempt() {
        // Spec 5.4: a cut may not fall before the succession marker of an
        // attempt that is meant to stay open.
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (a, a2) = (b.attempt(), b.attempt());
        let in_a = grow(&mut tree, &Path::empty(b.epoch), vec![b.open(a), b.work()]);
        let live = grow(&mut tree, &in_a, vec![b.succeed(a, a2), b.work()]);
        assert_eq!(
            cut(&tree, &live, in_a.head_id(), vec![]).unwrap_err(),
            CutError::ReactivatesAttempt {
                retained: vec![a],
                live: vec![a2]
            }
        );
        // Within the successor, and before the whole chain, are both fine.
        let succession = live.parent().head_id();
        assert!(cut(&tree, &live, succession, vec![]).is_ok());
        assert!(cut(&tree, &live, None, vec![b.result(a2)]).is_ok());
    }

    #[test]
    fn unwinding_descendants_and_rewinding_within_an_attempt_are_legal() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (a, inner) = (b.attempt(), b.attempt());
        let in_a = grow(&mut tree, &Path::empty(b.epoch), vec![b.open(a), b.work()]);
        let live = grow(&mut tree, &in_a, vec![b.work(), b.open(inner), b.work()]);
        let rewind = cut(&tree, &live, in_a.head_id(), vec![]).unwrap();
        assert_eq!(rewind.stack().attempt_ids(), [a]);
        assert_eq!(rewind.after(), in_a.head_id());
    }

    #[test]
    fn a_cut_point_must_be_on_the_live_path() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let base = grow(&mut tree, &Path::empty(b.epoch), vec![b.work()]);
        let left = grow(&mut tree, &base, vec![b.work()]);
        let right = grow(&mut tree, &base, vec![b.work()]);
        assert_eq!(
            cut(&tree, &right, left.head_id(), vec![]).unwrap_err(),
            CutError::NotOnPath {
                after: left.head_id()
            }
        );
    }

    #[test]
    fn added_entries_must_follow_the_cut_point() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let live = grow(&mut tree, &Path::empty(b.epoch), vec![b.work(), b.work()]);
        // Linked after the head instead of after the cut point.
        let added = link(vec![b.work()], live.head_id());
        assert!(matches!(
            LegalCut::validate(&tree, &live, live.parent().head_id(), added, &CallAndResult),
            Err(CutError::Tree(TreeError::WrongParent { .. }))
        ));
    }

    #[test]
    fn a_cut_from_another_tree_is_refused() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let mut other = EntryTree::new(b.epoch);
        let live = grow(&mut tree, &Path::empty(b.epoch), vec![b.work()]);
        let legal = cut(&tree, &live, None, vec![b.work()]).unwrap();
        assert_eq!(
            other.cut_and_extend(legal).unwrap_err(),
            TreeError::ForeignPath
        );
    }
}
