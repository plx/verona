//! The entry tree, the paths through it, and the attempt stack derived from a
//! path (spec 4.2, 4.7, 5.2, 5.3). Owned by #94.
//!
//! Every entry is created once, by one transition, after one predecessor, so
//! the entries of an epoch form a tree. A context is the path from the
//! epoch's root to a selected head (spec 4.2):
//!
//! ```text
//! entries(head) = entries(parent(head)) + [head]
//! ```
//!
//! [`EntryTree`] holds the entries of one epoch. It only grows: an entry,
//! once inserted, never moves and is never edited (invariant 3). A [`Path`]
//! is one selection through the tree, the shape a context revision has. Paths
//! share structure: each entry's node points at its parent's node, so a path
//! is one pointer, an ancestor of a path is another path for free, and two
//! paths that share a prefix share its nodes (spec 5.3).
//!
//! Within an epoch there are two transitions, and only two (spec 5.2,
//! invariant 4):
//!
//! - [`EntryTree::extend`] adds entries after the current head.
//! - [`EntryTree::cut_and_extend`] keeps an ancestor of the current head and
//!   adds entries after it. It takes a [`LegalCut`], which only the validator
//!   in [`crate::cut`] can make.
//!
//! ```
//! use verona_model::entry::{ContextEntry, EntryBase, EntryBody, Retention};
//! use verona_model::id::{IdGen, ObjectRef, SequentialIdGen};
//! use verona_model::refs::EventRef;
//! use verona_model::tree::EntryTree;
//!
//! let ids = SequentialIdGen::new();
//! let epoch = ids.next_id();
//! let defined_by = EventRef { session_id: ids.next_id(), event_id: ids.next_id() };
//! let mut tree = EntryTree::new(epoch);
//!
//! let first = ContextEntry {
//!     base: EntryBase {
//!         id: ids.next_id(),
//!         epoch_id: epoch,
//!         parent: None,
//!         retention: Retention::Region,
//!         derived_from: vec![],
//!         defined_by,
//!     },
//!     body: EntryBody::Content {
//!         content_ref: ObjectRef::of(b"hello"),
//!         source_refs: vec![],
//!         origin_attempt_id: None,
//!         protocol_group_id: None,
//!     },
//! };
//! let first_id = first.id();
//! let root = tree.root();
//! let path = tree.extend(&root, vec![first]).unwrap();
//! assert_eq!(path.head_id(), Some(first_id));
//! assert_eq!(path.len(), 1);
//! ```
//!
//! [`LegalCut`]: crate::cut::LegalCut

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use crate::cut::LegalCut;
use crate::entry::{ContextEntry, EntryBody};
use crate::id::{AttemptId, EntryId, EpochId};

/// One entry and the path that leads to it.
///
/// Every entry has exactly one path from its epoch's root, so the tree keeps
/// one node per entry and paths are pointers to nodes.
struct Node {
    entry: ContextEntry,
    parent: Option<Arc<Node>>,
    len: usize,
}

/// The entries of one epoch, as a tree (spec 4.2).
///
/// The tree only grows. It never removes or edits an entry, so a [`Path`]
/// taken from it stays valid for as long as anyone holds it, whatever
/// transitions happen afterward (invariant 3).
///
/// Cloning a tree copies its index of shared nodes, not the entries.
#[derive(Clone)]
pub struct EntryTree {
    epoch_id: EpochId,
    nodes: HashMap<EntryId, Arc<Node>>,
}

impl fmt::Debug for EntryTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EntryTree")
            .field("epoch_id", &self.epoch_id)
            .field("entries", &self.nodes.len())
            .finish()
    }
}

impl EntryTree {
    /// An empty tree for one epoch.
    #[must_use]
    pub fn new(epoch_id: EpochId) -> Self {
        Self {
            epoch_id,
            nodes: HashMap::new(),
        }
    }

    /// The epoch whose entries this tree holds.
    #[must_use]
    pub const fn epoch_id(&self) -> EpochId {
        self.epoch_id
    }

    /// How many entries the tree holds, on every path together.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the tree holds no entries yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The entry with this id, if the tree holds it.
    #[must_use]
    pub fn get(&self, id: EntryId) -> Option<&ContextEntry> {
        self.nodes.get(&id).map(|node| &node.entry)
    }

    /// Whether the tree holds an entry with this id.
    #[must_use]
    pub fn contains(&self, id: EntryId) -> bool {
        self.nodes.contains_key(&id)
    }

    /// The empty path of this epoch, which selects no entries.
    #[must_use]
    pub const fn root(&self) -> Path {
        Path::empty(self.epoch_id)
    }

    /// The path that ends at `head`: the context whose last entry is `head`.
    /// `None` gives the empty path.
    ///
    /// Returns `None` when the tree holds no entry with that id.
    #[must_use]
    pub fn path_to(&self, head: Option<EntryId>) -> Option<Path> {
        match head {
            None => Some(self.root()),
            Some(id) => self.nodes.get(&id).map(|node| Path {
                epoch_id: self.epoch_id,
                head: Some(Arc::clone(node)),
            }),
        }
    }

    /// Whether `path` is a path through this tree: its head is this tree's
    /// entry, at the same node.
    #[must_use]
    pub fn holds(&self, path: &Path) -> bool {
        path.epoch_id == self.epoch_id
            && match &path.head {
                None => true,
                Some(head) => self
                    .nodes
                    .get(&head.entry.id())
                    .is_some_and(|node| Arc::ptr_eq(node, head)),
            }
    }

    /// Extends `from` with `added`: the extend transition (spec 5.2).
    ///
    /// The added entries follow `from`'s head in order. The first names that
    /// head as its parent, and each later one names the entry before it.
    /// Extending is always legal with respect to provider protocol groups: a
    /// path may end inside an open tool round while it waits for results
    /// (spec 4.4).
    ///
    /// # Errors
    ///
    /// Fails, leaving the tree unchanged, when `added` is empty, when `from`
    /// is not a path through this tree, when an added entry belongs to
    /// another epoch, names the wrong parent, or reuses an id, or when the
    /// resulting path's attempt stack cannot be derived ([`StackError`]).
    pub fn extend(&mut self, from: &Path, added: Vec<ContextEntry>) -> Result<Path, TreeError> {
        if added.is_empty() {
            return Err(TreeError::NothingAdded);
        }
        if !self.holds(from) {
            return Err(TreeError::ForeignPath);
        }
        self.check_added(from, &added)?;
        let mut stack = from.stack()?;
        for entry in &added {
            stack.apply(entry)?;
        }
        Ok(self.insert(from, added))
    }

    /// Applies a validated cut: the cut-and-extend transition (spec 5.2).
    ///
    /// The new path is the cut's retained basis followed by the entries the
    /// cut was validated with. Everything the cut checked was checked against
    /// the sequence this produces (spec 4.4).
    ///
    /// # Errors
    ///
    /// Fails, leaving the tree unchanged, when the cut was validated against
    /// a different tree, or when one of its added entries now has an id the
    /// tree already holds.
    pub fn cut_and_extend(&mut self, cut: LegalCut) -> Result<Path, TreeError> {
        let (from, basis, added) = cut.into_parts();
        if !self.holds(&from) {
            return Err(TreeError::ForeignPath);
        }
        self.check_added(&basis, &added)?;
        Ok(self.insert(&basis, added))
    }

    /// Checks that `added` can follow `from` in this tree.
    pub(crate) fn check_added(&self, from: &Path, added: &[ContextEntry]) -> Result<(), TreeError> {
        check_chain(self.epoch_id, from.head_id(), added)?;
        if let Some(entry) = added.iter().find(|entry| self.contains(entry.id())) {
            return Err(TreeError::DuplicateEntry { entry: entry.id() });
        }
        Ok(())
    }

    fn insert(&mut self, from: &Path, added: Vec<ContextEntry>) -> Path {
        let mut head = from.head.clone();
        for entry in added {
            let len = head.as_ref().map_or(0, |node| node.len) + 1;
            let id = entry.id();
            let node = Arc::new(Node {
                entry,
                parent: head,
                len,
            });
            self.nodes.insert(id, Arc::clone(&node));
            head = Some(node);
        }
        Path {
            epoch_id: self.epoch_id,
            head,
        }
    }
}

/// Checks the parent links, epoch, and id uniqueness of entries that will
/// follow `head`.
pub(crate) fn check_chain(
    epoch_id: EpochId,
    head: Option<EntryId>,
    added: &[ContextEntry],
) -> Result<(), TreeError> {
    let mut expected_parent = head;
    let mut seen = HashSet::new();
    for entry in added {
        if entry.base.epoch_id != epoch_id {
            return Err(TreeError::WrongEpoch {
                entry: entry.id(),
                expected: epoch_id,
                found: entry.base.epoch_id,
            });
        }
        if entry.base.parent != expected_parent {
            return Err(TreeError::WrongParent {
                entry: entry.id(),
                expected: expected_parent,
                found: entry.base.parent,
            });
        }
        if !seen.insert(entry.id()) {
            return Err(TreeError::DuplicateEntry { entry: entry.id() });
        }
        expected_parent = Some(entry.id());
    }
    Ok(())
}

/// Why the tree refused a transition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TreeError {
    /// An extend must add at least one entry (spec 5.2).
    #[error("an extend must add at least one entry")]
    NothingAdded,
    /// The path the transition starts from is not a path through this tree.
    #[error("the path is not a path through this tree")]
    ForeignPath,
    /// An added entry belongs to another epoch.
    #[error("entry {entry} belongs to epoch {found}, not {expected}")]
    WrongEpoch {
        /// The entry.
        entry: EntryId,
        /// The tree's epoch.
        expected: EpochId,
        /// The entry's epoch.
        found: EpochId,
    },
    /// An added entry does not name the entry before it as its parent.
    #[error("entry {entry} names parent {found:?}, but follows {expected:?}")]
    WrongParent {
        /// The entry.
        entry: EntryId,
        /// The entry it follows, or `None` at the start of the epoch.
        expected: Option<EntryId>,
        /// The parent it names.
        found: Option<EntryId>,
    },
    /// An added entry reuses an id the tree holds, or that another added
    /// entry has. Entries are created once (spec 4.2).
    #[error("entry {entry} already exists")]
    DuplicateEntry {
        /// The repeated id.
        entry: EntryId,
    },
    /// The resulting path's scope markers do not derive a stack (spec 4.7).
    #[error(transparent)]
    Stack(#[from] StackError),
}

/// One selection through an epoch's entry tree: the entries from the root to
/// a head (spec 4.2).
///
/// Cloning a path copies one pointer. Paths taken from the same tree share
/// their common prefix.
#[derive(Clone)]
pub struct Path {
    epoch_id: EpochId,
    head: Option<Arc<Node>>,
}

impl fmt::Debug for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Path")
            .field("epoch_id", &self.epoch_id)
            .field("entries", &self.ids())
            .finish_non_exhaustive()
    }
}

impl PartialEq for Path {
    /// Two paths are equal when they select the same entries of the same
    /// epoch.
    fn eq(&self, other: &Self) -> bool {
        self.epoch_id == other.epoch_id && self.head_id() == other.head_id()
    }
}

impl Eq for Path {}

impl Path {
    /// The empty path of an epoch.
    #[must_use]
    pub const fn empty(epoch_id: EpochId) -> Self {
        Self {
            epoch_id,
            head: None,
        }
    }

    /// The epoch this path belongs to.
    #[must_use]
    pub const fn epoch_id(&self) -> EpochId {
        self.epoch_id
    }

    /// The last entry on the path, or `None` for the empty path.
    #[must_use]
    pub fn head(&self) -> Option<&ContextEntry> {
        self.head.as_deref().map(|node| &node.entry)
    }

    /// The id of the last entry on the path, or `None` for the empty path.
    #[must_use]
    pub fn head_id(&self) -> Option<EntryId> {
        self.head().map(ContextEntry::id)
    }

    /// How many entries the path selects.
    #[must_use]
    pub fn len(&self) -> usize {
        self.head.as_ref().map_or(0, |node| node.len)
    }

    /// Whether the path selects no entries.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// The entries from the head back to the root.
    pub fn iter_rev(&self) -> impl Iterator<Item = &ContextEntry> {
        let mut next = self.head.as_deref();
        std::iter::from_fn(move || {
            let node = next?;
            next = node.parent.as_deref();
            Some(&node.entry)
        })
    }

    /// The entries from the root to the head, in context order.
    #[must_use]
    pub fn entries(&self) -> Vec<&ContextEntry> {
        let mut entries: Vec<_> = self.iter_rev().collect();
        entries.reverse();
        entries
    }

    /// The entry ids from the root to the head, in context order.
    #[must_use]
    pub fn ids(&self) -> Vec<EntryId> {
        self.entries().into_iter().map(ContextEntry::id).collect()
    }

    /// Whether the path selects the entry with this id.
    #[must_use]
    pub fn contains(&self, id: EntryId) -> bool {
        self.iter_rev().any(|entry| entry.id() == id)
    }

    /// The ancestor of this path that ends after `after`: the context a cut
    /// at that position keeps. `None` gives the empty path.
    ///
    /// Returns `None` when this path does not select `after`.
    #[must_use]
    pub fn prefix_through(&self, after: Option<EntryId>) -> Option<Self> {
        let Some(after) = after else {
            return Some(Self::empty(self.epoch_id));
        };
        let mut next = self.head.as_ref();
        while let Some(node) = next {
            if node.entry.id() == after {
                return Some(Self {
                    epoch_id: self.epoch_id,
                    head: Some(Arc::clone(node)),
                });
            }
            next = node.parent.as_ref();
        }
        None
    }

    /// Whether this path is a prefix of `other`, which is the ancestor test
    /// (spec 4.2). Every path is a prefix of itself.
    #[must_use]
    pub fn is_prefix_of(&self, other: &Self) -> bool {
        if self.epoch_id != other.epoch_id || self.len() > other.len() {
            return false;
        }
        other.at_len(self.len()).head_id() == self.head_id()
    }

    /// The longest common prefix of two paths of the same epoch, where the
    /// difference between them starts (spec 4.2). Paths of different epochs
    /// share nothing, so their common prefix is this path's empty path.
    #[must_use]
    pub fn common_prefix(&self, other: &Self) -> Self {
        if self.epoch_id != other.epoch_id {
            return Self::empty(self.epoch_id);
        }
        let len = self.len().min(other.len());
        let mut a = self.at_len(len);
        let mut b = other.at_len(len);
        while a.head_id() != b.head_id() {
            a = a.parent();
            b = b.parent();
        }
        a
    }

    /// The entries of this path that come after `prefix`, in context order:
    /// what a cut to `prefix` removes.
    ///
    /// Returns `None` when `prefix` is not a prefix of this path.
    #[must_use]
    pub fn after(&self, prefix: &Self) -> Option<Vec<&ContextEntry>> {
        if !prefix.is_prefix_of(self) {
            return None;
        }
        let mut removed: Vec<_> = self.iter_rev().take(self.len() - prefix.len()).collect();
        removed.reverse();
        Some(removed)
    }

    /// The path without its head. The empty path is its own parent.
    #[must_use]
    pub fn parent(&self) -> Self {
        Self {
            epoch_id: self.epoch_id,
            head: self.head.as_ref().and_then(|node| node.parent.clone()),
        }
    }

    /// The prefix of this path with `len` entries. `len` past the end gives
    /// the whole path.
    fn at_len(&self, len: usize) -> Self {
        let mut path = self.clone();
        while path.len() > len {
            path = path.parent();
        }
        path
    }

    /// The stack of open attempts derived from this path's scope markers
    /// (spec 4.7).
    ///
    /// # Errors
    ///
    /// Fails when a marker cannot apply: see [`StackError`]. A path built by
    /// [`EntryTree`] transitions always derives a stack.
    pub fn stack(&self) -> Result<AttemptStack, StackError> {
        let mut stack = AttemptStack::default();
        for entry in self.entries() {
            stack.apply(entry)?;
        }
        Ok(stack)
    }
}

/// An attempt on the derived stack, with where it can be returned to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpenAttempt {
    /// The open attempt.
    pub attempt_id: AttemptId,
    /// The marker that put the attempt on the stack: its `scope_open`, or the
    /// `scope_succession` that made it the successor.
    pub marker: EntryId,
    /// The attempt's resume point: the cut falls after this entry, and
    /// `None` is the start of the epoch (spec 4.7).
    ///
    /// It is the entry immediately before the attempt's opening marker. An
    /// attempt that arrived by succession inherits the resume point of the
    /// attempt it replaced.
    pub resume_point: Option<EntryId>,
}

/// The stack of open attempts, derived by walking a path from the root
/// (spec 4.7).
///
/// - `scope_open(a)` pushes `a`.
/// - `scope_succession(a, b)` replaces `a` with `b`. `a` must be on the
///   stack.
/// - Other entries leave the stack unchanged.
///
/// Invariant 10 requires the result to equal the session's open attempts, in
/// order. The stack is derived, never stored as a source of truth.
///
/// Two stacks are equal when they hold the same frames.
#[derive(Debug, Clone, Default)]
pub struct AttemptStack {
    frames: Vec<OpenAttempt>,
    /// Every attempt a marker on the path has introduced, open or not, so
    /// that no attempt is opened twice (invariant 11).
    introduced: HashSet<AttemptId>,
    last: Option<EntryId>,
}

impl PartialEq for AttemptStack {
    fn eq(&self, other: &Self) -> bool {
        self.frames == other.frames
    }
}

impl Eq for AttemptStack {}

impl AttemptStack {
    /// The open attempts, outermost first.
    #[must_use]
    pub fn frames(&self) -> &[OpenAttempt] {
        &self.frames
    }

    /// The open attempt ids, outermost first.
    #[must_use]
    pub fn attempt_ids(&self) -> Vec<AttemptId> {
        self.frames.iter().map(|frame| frame.attempt_id).collect()
    }

    /// The innermost open attempt.
    #[must_use]
    pub fn top(&self) -> Option<&OpenAttempt> {
        self.frames.last()
    }

    /// How many attempts are open.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether no attempt is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The frame for this attempt, if it is open.
    #[must_use]
    pub fn find(&self, attempt_id: AttemptId) -> Option<&OpenAttempt> {
        self.frames
            .iter()
            .find(|frame| frame.attempt_id == attempt_id)
    }

    /// Whether this attempt is open.
    #[must_use]
    pub fn is_open(&self, attempt_id: AttemptId) -> bool {
        self.find(attempt_id).is_some()
    }

    /// Whether this stack's attempts are a prefix of `other`'s, in order
    /// (spec 5.4).
    #[must_use]
    pub fn is_prefix_of(&self, other: &Self) -> bool {
        self.frames.len() <= other.frames.len()
            && self
                .frames
                .iter()
                .zip(&other.frames)
                .all(|(a, b)| a.attempt_id == b.attempt_id)
    }

    /// Applies the next entry on the path.
    ///
    /// # Errors
    ///
    /// See [`StackError`].
    pub fn apply(&mut self, entry: &ContextEntry) -> Result<(), StackError> {
        match entry.body {
            EntryBody::ScopeOpen { attempt_id } => {
                if !self.introduced.insert(attempt_id) {
                    return Err(StackError::Reopened {
                        entry: entry.id(),
                        attempt_id,
                    });
                }
                self.frames.push(OpenAttempt {
                    attempt_id,
                    marker: entry.id(),
                    resume_point: self.last,
                });
            }
            EntryBody::ScopeSuccession {
                from_attempt_id,
                to_attempt_id,
            } => {
                let Some(frame) = self
                    .frames
                    .iter_mut()
                    .find(|frame| frame.attempt_id == from_attempt_id)
                else {
                    return Err(StackError::SucceedsClosed {
                        entry: entry.id(),
                        attempt_id: from_attempt_id,
                    });
                };
                if !self.introduced.insert(to_attempt_id) {
                    return Err(StackError::Reopened {
                        entry: entry.id(),
                        attempt_id: to_attempt_id,
                    });
                }
                frame.attempt_id = to_attempt_id;
                frame.marker = entry.id();
            }
            EntryBody::Content { .. }
            | EntryBody::Capability { .. }
            | EntryBody::ScopeResult { .. } => {}
        }
        self.last = Some(entry.id());
        Ok(())
    }
}

/// Why a path's scope markers do not derive a stack (spec 4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StackError {
    /// A `scope_succession` names an attempt that is not on the stack.
    #[error("marker {entry} succeeds {attempt_id}, which is not open")]
    SucceedsClosed {
        /// The succession marker.
        entry: EntryId,
        /// The attempt it names as the one replaced.
        attempt_id: AttemptId,
    },
    /// A marker opens an attempt that an earlier marker on the path already
    /// introduced. A closed attempt is never reopened under its old id
    /// (invariant 11).
    #[error("marker {entry} opens {attempt_id}, which the path already introduced")]
    Reopened {
        /// The marker.
        entry: EntryId,
        /// The attempt it opens again.
        attempt_id: AttemptId,
    },
}

/// Builders shared by the tests of the tree, cut, and carry modules.
#[cfg(test)]
pub(crate) mod test_support {
    use crate::cut::{ProtocolRules, protocol_group};
    use crate::entry::{ContextEntry, EntryBase, EntryBody, Retention};
    use crate::id::{
        AttemptId, EntryId, EpochId, IdGen, ObjectRef, ProtocolGroupId, SequentialIdGen,
    };
    use crate::refs::{EntryRef, EventRef};

    /// Makes entries for one epoch with fresh ids.
    pub(crate) struct Builder {
        pub(crate) ids: SequentialIdGen,
        pub(crate) epoch: EpochId,
        pub(crate) defined_by: EventRef,
    }

    impl Builder {
        pub(crate) fn new() -> Self {
            let ids = SequentialIdGen::new();
            let epoch = ids.next_id();
            let defined_by = EventRef {
                session_id: ids.next_id(),
                event_id: ids.next_id(),
            };
            Self {
                ids,
                epoch,
                defined_by,
            }
        }

        pub(crate) fn attempt(&self) -> AttemptId {
            self.ids.next_id()
        }

        pub(crate) fn group(&self) -> ProtocolGroupId {
            self.ids.next_id()
        }

        pub(crate) fn entry(&self, retention: Retention, body: EntryBody) -> ContextEntry {
            ContextEntry {
                base: EntryBase {
                    id: self.ids.next_id(),
                    epoch_id: self.epoch,
                    parent: None,
                    retention,
                    derived_from: vec![],
                    defined_by: self.defined_by,
                },
                body,
            }
        }

        pub(crate) fn content(
            &self,
            retention: Retention,
            group: Option<ProtocolGroupId>,
        ) -> ContextEntry {
            self.entry(
                retention,
                EntryBody::Content {
                    content_ref: ObjectRef::of(b"content"),
                    source_refs: vec![],
                    origin_attempt_id: None,
                    protocol_group_id: group,
                },
            )
        }

        pub(crate) fn work(&self) -> ContextEntry {
            self.content(Retention::Region, None)
        }

        pub(crate) fn open(&self, attempt_id: AttemptId) -> ContextEntry {
            self.entry(Retention::Region, EntryBody::ScopeOpen { attempt_id })
        }

        pub(crate) fn succeed(&self, from: AttemptId, to: AttemptId) -> ContextEntry {
            self.entry(
                Retention::Region,
                EntryBody::ScopeSuccession {
                    from_attempt_id: from,
                    to_attempt_id: to,
                },
            )
        }

        pub(crate) fn result(&self, attempt: AttemptId) -> ContextEntry {
            self.entry(
                Retention::Region,
                EntryBody::ScopeResult {
                    represented_attempt_id: attempt,
                    outcome_id: self.ids.next_id(),
                    projection_id: self.ids.next_id(),
                },
            )
        }

        /// A copy of `original`: the same body and retention, listing the
        /// original in `derived_from`.
        pub(crate) fn copy(&self, original: &ContextEntry) -> ContextEntry {
            let mut copy = self.entry(original.base.retention, original.body.clone());
            copy.base.derived_from = vec![EntryRef {
                session_id: self.defined_by.session_id,
                entry_id: original.id(),
            }];
            copy
        }
    }

    /// Sets each entry's parent so that they follow `after` in order.
    pub(crate) fn link(
        mut entries: Vec<ContextEntry>,
        after: Option<EntryId>,
    ) -> Vec<ContextEntry> {
        let mut parent = after;
        for entry in &mut entries {
            entry.base.parent = parent;
            parent = Some(entry.id());
        }
        entries
    }

    /// A test rule: a group is complete when it has at least two members (a
    /// call and its result, or an entering call and its scope's opening
    /// acknowledgment), or when its one member is followed by a scope result
    /// (the scope entered through the call has returned, spec 13.2).
    #[derive(Debug)]
    pub(crate) struct CallAndResult;

    impl ProtocolRules for CallAndResult {
        fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
            let mut members = sequence
                .iter()
                .enumerate()
                .filter(|(_, entry)| protocol_group(entry) == Some(group));
            match (members.next(), members.next()) {
                (Some(_), Some(_)) => true,
                (Some((at, _)), None) => sequence[at + 1..]
                    .iter()
                    .any(|entry| matches!(entry.body, EntryBody::ScopeResult { .. })),
                (None, _) => false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Builder, link};
    use super::*;
    use crate::entry::Retention;
    use crate::id::IdGen;

    fn grow(tree: &mut EntryTree, from: &Path, entries: Vec<ContextEntry>) -> Path {
        let entries = link(entries, from.head_id());
        tree.extend(from, entries).unwrap()
    }

    #[test]
    fn extend_selects_a_path_from_the_root() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (w1, w2, w3) = (b.work(), b.work(), b.work());
        let ids = [w1.id(), w2.id(), w3.id()];
        let p2 = grow(&mut tree, &Path::empty(b.epoch), vec![w1, w2]);
        let p3 = grow(&mut tree, &p2, vec![w3]);
        assert_eq!(p3.ids(), ids);
        assert_eq!(p3.len(), 3);
        assert_eq!(p3.head_id(), Some(ids[2]));
        assert!(p2.is_prefix_of(&p3));
        assert!(!p3.is_prefix_of(&p2));
        assert!(tree.root().is_prefix_of(&p3));
        assert_eq!(tree.path_to(Some(ids[1])), Some(p2.clone()));
        assert_eq!(p3.prefix_through(Some(ids[1])), Some(p2.clone()));
        assert_eq!(p3.prefix_through(None), Some(tree.root()));
        let removed: Vec<_> = p3.after(&p2).unwrap().iter().map(|e| e.id()).collect();
        assert_eq!(removed, [ids[2]]);
        assert!(p2.after(&p3).is_none());
    }

    #[test]
    fn branches_share_their_common_prefix() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let base = grow(&mut tree, &Path::empty(b.epoch), vec![b.work(), b.work()]);
        let left = grow(&mut tree, &base, vec![b.work(), b.work()]);
        let right = grow(&mut tree, &base, vec![b.work()]);
        assert_eq!(left.common_prefix(&right), base);
        assert_eq!(right.common_prefix(&left), base);
        assert_eq!(left.common_prefix(&left), left);
        assert_eq!(tree.len(), 5);
    }

    #[test]
    fn extend_rejects_bad_entries_and_leaves_the_tree_unchanged() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let path = grow(&mut tree, &Path::empty(b.epoch), vec![b.work()]);

        assert_eq!(tree.extend(&path, vec![]), Err(TreeError::NothingAdded));

        let orphan = b.work();
        assert!(matches!(
            tree.extend(&path, vec![orphan]),
            Err(TreeError::WrongParent { .. })
        ));

        let mut other_epoch = link(vec![b.work()], path.head_id());
        other_epoch[0].base.epoch_id = b.ids.next_id();
        assert!(matches!(
            tree.extend(&path, other_epoch),
            Err(TreeError::WrongEpoch { .. })
        ));

        let again = link(vec![path.head().unwrap().clone()], path.head_id());
        assert!(matches!(
            tree.extend(&path, again),
            Err(TreeError::DuplicateEntry { .. } | TreeError::WrongParent { .. })
        ));

        let mut other = EntryTree::new(b.epoch);
        let foreign = grow(&mut other, &Path::empty(b.epoch), vec![b.work()]);
        assert_eq!(
            tree.extend(&foreign, link(vec![b.work()], foreign.head_id())),
            Err(TreeError::ForeignPath)
        );
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn entries_and_old_paths_never_change() {
        // Invariant 3.
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let first = grow(&mut tree, &Path::empty(b.epoch), vec![b.work(), b.work()]);
        let snapshot: Vec<ContextEntry> = first.entries().into_iter().cloned().collect();
        let ids = first.ids();
        let _ = grow(&mut tree, &first, vec![b.work()]);
        let _ = grow(&mut tree, &first.parent(), vec![b.work()]);
        assert_eq!(first.ids(), ids);
        for entry in &snapshot {
            assert_eq!(tree.get(entry.id()), Some(entry));
        }
    }

    #[test]
    fn stack_follows_the_examples_in_spec_4_7() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (a, bb, a2) = (b.attempt(), b.attempt(), b.attempt());
        let p = grow(&mut tree, &Path::empty(b.epoch), vec![b.work()]);

        // P, open(A), work(A), open(B), work(B)   stack: A, B
        let open_a = b.open(a);
        let open_a_id = open_a.id();
        let in_a = grow(&mut tree, &p, vec![open_a, b.work()]);
        let in_b = grow(&mut tree, &in_a, vec![b.open(bb), b.work()]);
        let stack = in_b.stack().unwrap();
        assert_eq!(stack.attempt_ids(), [a, bb]);
        assert_eq!(stack.frames()[0].resume_point, p.head_id());
        assert_eq!(stack.frames()[1].resume_point, in_a.head_id());

        // P, open(A), work(A), result(B)   stack: A
        let returned = grow(&mut tree, &in_a, vec![b.result(bb)]);
        assert_eq!(returned.stack().unwrap().attempt_ids(), [a]);

        // P, result(A)   stack: empty
        let done = grow(&mut tree, &p, vec![b.result(a)]);
        assert!(done.stack().unwrap().is_empty());

        // P, open(A), work(A), succeed(A, A2), more work   stack: A2
        let succ = b.succeed(a, a2);
        let succ_id = succ.id();
        let succeeded = grow(&mut tree, &in_a, vec![succ, b.work()]);
        let stack = succeeded.stack().unwrap();
        assert_eq!(stack.attempt_ids(), [a2]);
        let frame = stack.top().unwrap();
        assert_eq!(frame.marker, succ_id);
        assert_eq!(
            frame.resume_point,
            p.head_id(),
            "A2 inherits A's resume point"
        );
        assert_ne!(frame.resume_point, Some(open_a_id));
        assert!(!stack.is_open(a));
    }

    #[test]
    fn markers_that_cannot_apply_are_refused() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let (a, a2, x) = (b.attempt(), b.attempt(), b.attempt());
        let in_a = grow(&mut tree, &Path::empty(b.epoch), vec![b.open(a)]);

        let bad = link(vec![b.succeed(x, a2)], in_a.head_id());
        assert!(matches!(
            tree.extend(&in_a, bad),
            Err(TreeError::Stack(StackError::SucceedsClosed { .. }))
        ));

        let reopen = link(vec![b.open(a)], in_a.head_id());
        assert!(matches!(
            tree.extend(&in_a, reopen),
            Err(TreeError::Stack(StackError::Reopened { .. }))
        ));

        // A superseded attempt cannot come back either.
        let succeeded = grow(&mut tree, &in_a, vec![b.succeed(a, a2)]);
        let back = link(vec![b.open(a)], succeeded.head_id());
        assert!(matches!(
            tree.extend(&succeeded, back),
            Err(TreeError::Stack(StackError::Reopened { .. }))
        ));
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn retention_does_not_change_the_tree() {
        let b = Builder::new();
        let mut tree = EntryTree::new(b.epoch);
        let path = grow(
            &mut tree,
            &Path::empty(b.epoch),
            vec![b.content(Retention::SESSION, None), b.work()],
        );
        assert_eq!(path.len(), 2);
    }
}

/// Property tests for invariants 3, 4, 7, 9 and 10 of spec 18.1, over random
/// sequences of appends, tool rounds, scope entries (plain, and through a
/// tool call with an opening acknowledgment), successions, finishes, and
/// rewinds.
#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::test_support::{Builder, CallAndResult, link};
    use super::*;
    use crate::carry::anchor_open;
    use crate::cut::LegalCut;
    use crate::entry::{Anchor, Retention};
    use crate::id::{ObjectRef, ProtocolGroupId};

    #[derive(Debug, Clone)]
    enum Op {
        Append(u8, u8),
        Call,
        Answer,
        Enter,
        EnterByCall,
        Succeed,
        Finish,
        Rewind(u16),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => (any::<u8>(), any::<u8>()).prop_map(|(r, k)| Op::Append(r, k)),
            1 => Just(Op::Call),
            1 => Just(Op::Answer),
            1 => Just(Op::Enter),
            1 => Just(Op::EnterByCall),
            1 => Just(Op::Succeed),
            2 => Just(Op::Finish),
            2 => any::<u16>().prop_map(Op::Rewind),
        ]
    }

    /// The session's own record of an open attempt, kept apart from the
    /// stack the path derives.
    #[derive(Debug, Clone, Copy)]
    struct Frame {
        attempt: AttemptId,
        /// The marker that made this attempt current.
        marker: EntryId,
        /// The opening marker of the succession chain it belongs to.
        origin: EntryId,
    }

    struct Sim {
        b: Builder,
        tree: EntryTree,
        live: Path,
        open: Vec<Frame>,
        /// Calls still waiting for their result: the group and the call.
        pending: Vec<(ProtocolGroupId, EntryId)>,
        paths: Vec<(Path, Vec<EntryId>)>,
        snapshots: Vec<ContextEntry>,
        trigger: ObjectRef,
    }

    impl Sim {
        fn new() -> Self {
            let b = Builder::new();
            let tree = EntryTree::new(b.epoch);
            let live = tree.root();
            Self {
                b,
                tree,
                live,
                open: vec![],
                pending: vec![],
                paths: vec![],
                snapshots: vec![],
                trigger: ObjectRef::of(b"trigger"),
            }
        }

        fn extend(&mut self, entries: Vec<ContextEntry>) {
            let entries = link(entries, self.live.head_id());
            let added: Vec<_> = entries.iter().map(ContextEntry::id).collect();
            self.snapshots.extend(entries.iter().cloned());
            let next = self.tree.extend(&self.live, entries).unwrap();
            // Invariant 4: an extend keeps the whole current path.
            assert!(self.live.is_prefix_of(&next));
            self.commit(next, &added);
        }

        /// The anchored entries that `removed` drops while their anchor
        /// stays open, given the attempts open afterward.
        fn must_carry<'a>(
            removed: &[&'a ContextEntry],
            open: &AttemptStack,
        ) -> Vec<&'a ContextEntry> {
            removed
                .iter()
                .copied()
                .filter(|e| {
                    e.base
                        .retention
                        .anchor()
                        .is_some_and(|a| anchor_open(a, open))
                })
                .collect()
        }

        fn cut(
            &mut self,
            after: Option<EntryId>,
            mut added: Vec<ContextEntry>,
            open_after: Vec<Frame>,
        ) {
            let basis = self.live.prefix_through(after).unwrap();
            let removed = self.live.after(&basis).unwrap();
            let mut expected = AttemptStack::default();
            for entry in basis.entries().into_iter().chain(&added) {
                expected.apply(entry).unwrap();
            }
            let carry: Vec<ContextEntry> = Self::must_carry(&removed, &expected)
                .into_iter()
                .map(|e| self.b.copy(e))
                .collect();

            // Without its carry set, the transition fails the carry check
            // exactly when there was something to carry (invariant 9).
            let bare = LegalCut::validate(
                &self.tree,
                &self.live,
                after,
                link(added.clone(), after),
                &CallAndResult,
            )
            .unwrap();
            let uncarried: Vec<EntryId> = bare
                .check_carry(&[])
                .err()
                .map(|e| e.uncarried.iter().map(|u| u.entry).collect())
                .unwrap_or_default();
            let want: Vec<EntryId> = carry
                .iter()
                .map(|c| c.base.derived_from[0].entry_id)
                .collect();
            assert_eq!(uncarried, want);
            assert_eq!(
                bare.check_carry(&want),
                Ok(()),
                "dispositions settle them too"
            );

            added.extend(carry);
            let added = link(added, after);
            let ids: Vec<_> = added.iter().map(ContextEntry::id).collect();
            self.snapshots.extend(added.iter().cloned());
            let legal =
                LegalCut::validate(&self.tree, &self.live, after, added, &CallAndResult).unwrap();
            legal.check_carry(&[]).unwrap();
            assert_eq!(legal.basis(), &basis);
            let old = self.live.clone();
            let next = self.tree.cut_and_extend(legal).unwrap();

            // Invariant 4: the new path is a retained ancestor plus the
            // added entries.
            assert!(basis.is_prefix_of(&old));
            assert!(basis.is_prefix_of(&next));
            // Invariant 9, checked directly on the two paths.
            for entry in old.after(&basis).unwrap() {
                let Some(anchor) = entry.base.retention.anchor() else {
                    continue;
                };
                let still_open = match anchor {
                    Anchor::Session => true,
                    Anchor::Attempt(a) => open_after.iter().any(|f| f.attempt == a),
                };
                if still_open {
                    assert!(
                        next.iter_rev().any(|e| e
                            .base
                            .derived_from
                            .iter()
                            .any(|d| d.entry_id == entry.id())),
                        "anchored entry {} was dropped",
                        entry.id()
                    );
                }
            }
            self.open = open_after;
            self.commit(next, &ids);
        }

        fn commit(&mut self, next: Path, added: &[EntryId]) {
            let basis = self.live.common_prefix(&next);
            let tail: Vec<_> = next.after(&basis).unwrap().iter().map(|e| e.id()).collect();
            assert_eq!(
                tail, added,
                "the new path is its basis plus the added entries"
            );
            self.live = next;
            self.pending.retain(|(_, call)| self.live.contains(*call));
            self.paths.push((self.live.clone(), self.live.ids()));
            self.check();
        }

        fn check(&self) {
            // Invariant 10: the derived stack equals the open attempts.
            let stack = self.live.stack().unwrap();
            let open: Vec<_> = self.open.iter().map(|f| f.attempt).collect();
            assert_eq!(stack.attempt_ids(), open);
            // Invariant 3: entries and recorded paths never change.
            for entry in &self.snapshots {
                assert_eq!(self.tree.get(entry.id()), Some(entry));
            }
            for (path, ids) in &self.paths {
                assert_eq!(&path.ids(), ids);
                assert!(self.tree.holds(path));
            }
            // Invariant 7: every copy names entries that exist.
            for entry in self.live.iter_rev() {
                for source in &entry.base.derived_from {
                    assert!(self.tree.contains(source.entry_id));
                }
            }
        }

        fn run(&mut self, op: &Op) {
            match *op {
                Op::Append(r, k) => {
                    let retention = match r % 4 {
                        0 => Retention::Region,
                        2 if !self.open.is_empty() => Retention::anchored_to(
                            self.open[usize::from(k) % self.open.len()].attempt,
                        ),
                        1 | 2 => Retention::SESSION,
                        _ => Retention::Rederivable {
                            trigger_ref: self.trigger,
                        },
                    };
                    let entry = self.b.content(retention, None);
                    self.extend(vec![entry]);
                }
                Op::Call => {
                    let group = self.b.group();
                    let call = self.b.content(Retention::Region, Some(group));
                    self.pending.push((group, call.id()));
                    self.extend(vec![call]);
                }
                Op::Answer => {
                    if !self.pending.is_empty() {
                        let (group, _) = self.pending.remove(0);
                        let answer = self.b.content(Retention::Region, Some(group));
                        self.extend(vec![answer]);
                    }
                }
                Op::Enter => {
                    let attempt = self.b.attempt();
                    let marker = self.b.open(attempt);
                    let id = marker.id();
                    self.open.push(Frame {
                        attempt,
                        marker: id,
                        origin: id,
                    });
                    self.extend(vec![marker]);
                }
                Op::EnterByCall => {
                    // Spec 13.2: the call, the marker, then the opening
                    // acknowledgment, which answers the call while the
                    // attempt is open.
                    let group = self.b.group();
                    let call = self.b.content(Retention::Region, Some(group));
                    self.extend(vec![call]);
                    let attempt = self.b.attempt();
                    let marker = self.b.open(attempt);
                    let id = marker.id();
                    self.open.push(Frame {
                        attempt,
                        marker: id,
                        origin: id,
                    });
                    let ack = self.b.content(Retention::Region, Some(group));
                    self.extend(vec![marker, ack]);
                }
                Op::Succeed => {
                    if let Some(&top) = self.open.last() {
                        let next = self.b.attempt();
                        let marker = self.b.succeed(top.attempt, next);
                        let frame = self.open.last_mut().unwrap();
                        frame.attempt = next;
                        frame.marker = marker.id();
                        self.extend(vec![marker]);
                    }
                }
                Op::Finish => {
                    if let Some(&top) = self.open.last() {
                        // The resume point: just before the chain's opening
                        // marker.
                        let after = self.tree.get(top.origin).unwrap().base.parent;
                        let result = self.b.result(top.attempt);
                        let open_after = self.open[..self.open.len() - 1].to_vec();
                        self.cut(after, vec![result], open_after);
                    }
                }
                Op::Rewind(k) => self.rewind(usize::from(k) % (self.live.len() + 1)),
            }
        }

        fn rewind(&mut self, keep: usize) {
            let entries = self.live.entries();
            let after = keep.checked_sub(1).map(|i| entries[i].id());
            let retained: Vec<EntryId> = entries[..keep].iter().map(|e| e.id()).collect();
            let kept = |id: &EntryId| retained.contains(id);

            // The model's prediction, made without the validator. A cut
            // brings back a superseded attempt when it keeps a chain's
            // opening but drops its current marker. It leaves a round
            // divided or unanswered when it keeps a call whose group lost a
            // member or was complete before, and is not complete after, by
            // the test rule (two members, or one followed by a scope result).
            let reactivates = self
                .open
                .iter()
                .any(|f| kept(&f.origin) && !kept(&f.marker));
            let group_of = |e: &ContextEntry| crate::cut::protocol_group(e);
            let is_result = |e: &&ContextEntry| matches!(e.body, EntryBody::ScopeResult { .. });
            let divides = entries[..keep].iter().enumerate().any(|(i, call)| {
                let Some(group) = group_of(call) else {
                    return false;
                };
                if entries[..i].iter().any(|e| group_of(e) == Some(group)) {
                    return false;
                }
                let kept_members = entries[..keep]
                    .iter()
                    .filter(|e| group_of(e) == Some(group))
                    .count();
                let removed_members = entries[keep..]
                    .iter()
                    .filter(|e| group_of(e) == Some(group))
                    .count();
                let old_complete =
                    kept_members + removed_members >= 2 || entries[i + 1..].iter().any(is_result);
                let new_complete = kept_members >= 2 || entries[i + 1..keep].iter().any(is_result);
                (removed_members > 0 || (keep < entries.len() && old_complete)) && !new_complete
            });
            let verdict = LegalCut::validate(&self.tree, &self.live, after, vec![], &CallAndResult);
            assert_eq!(
                verdict.is_ok(),
                !reactivates && !divides,
                "keep {keep}: {verdict:?}"
            );
            if verdict.is_ok() {
                let open_after: Vec<Frame> = self
                    .open
                    .iter()
                    .copied()
                    .filter(|f| kept(&f.marker))
                    .collect();
                self.cut(after, vec![], open_after);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn invariants_hold_after_every_transition(ops in prop::collection::vec(op(), 1..60)) {
            let mut sim = Sim::new();
            for op in &ops {
                sim.run(op);
            }
        }
    }
}
