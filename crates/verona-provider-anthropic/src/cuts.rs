//! Protocol groups and legal cuts for the Messages API (spec 4.4, 4.5, 13.2).
//! Owned by #120.
//!
//! The model crate's cut validator ([`LegalCut::validate`]) judges whether a
//! rewind, fold, finish, or retry may cut the live context at a given entry.
//! It leaves one question to the provider: when is a protocol group
//! complete? [`MessagesRules`] answers it for the Messages API, so a cut it
//! allows never produces a request the API rejects for a divided tool round.
//! [`reasoning_effect`] says what the same cut does to Claude's signed
//! thinking.
//!
//! # Protocol groups
//!
//! A protocol group is one model response's tool calls together with
//! whatever answers them: the result entries, and the opening acknowledgment
//! of a scope the response entered through a call (spec 13.2). A group is
//! complete in a sequence when every call it holds is answered exactly once,
//! by a `tool_result` in the user message that directly follows the call's
//! assistant message, ahead of any other content in that message; and when
//! every result it holds answers one of its own calls. These are the API's
//! tool-result adjacency rules, the ones [`lower`] enforces.
//!
//! The answer to a call need not be a member of the group. After a scope
//! entered through a call closes, its `scope_result` entry lowers to the
//! call's `tool_result` and answers it (spec 13.2), so the rule looks at
//! what every entry lowers to, through [`EntryContent`]. Host-only entries,
//! such as the opening marker that sits inside the entering call's group,
//! lower to nothing, so the results on either side of one stay adjacent:
//!
//! ```text
//! While open:    ..., call(enter), open(A), ack(A), work(A)
//! After finish:  ..., call(enter), result(A)
//! ```
//!
//! # Which cuts this adapter exposes
//!
//! The spec asks which legal cuts the first adapter exposes (spec 4.4,
//! 18.3). This adapter exposes every cut the protocol groups allow and adds
//! no restriction of its own. With the Messages API's rules, that is:
//!
//! - after a completed tool round, which is after the last entry of the user
//!   message that answers it;
//! - after a user message, or an assistant message with no tool calls;
//! - at the resume point of any open attempt, when the transition adds what
//!   answers an entering call: the scope's result for a finish or unwind, or
//!   a fresh marker and acknowledgment for a retry;
//! - before the first entry.
//!
//! A cut between a call and its results, or between the results of one
//! round, is refused unless the entries the transition adds complete the
//! round. Which of the legal cuts the harness *offers* the model is policy,
//! decided outside the adapter (spec 4.4).
//!
//! A legal cut need not leave a context that is ready for a model call. A
//! context that ends with an assistant message is valid history, but the
//! newest models reject it as a request (prefill), so the harness adds the
//! next user turn or notice before it calls the model (spec 4.4).
//!
//! # Thinking
//!
//! On the models with preserved thinking, each thinking block is checked
//! against its prefix: `system`, `tools`, and every message before it. A
//! change to any of them makes the thinking that already follows the change
//! invalid, and the request can fail. Thinking before the change, and
//! thinking Claude produces afterward, stay valid. The thinking a request
//! sends must also be an unbroken run: the oldest or newest blocks may be
//! left out, but not one in between. [1]
//!
//! The data model never edits an earlier message (spec 4.2, 4.5), so the
//! only "edits" a cut makes are at its own position:
//!
//! - **Retained entries** keep their thinking. Their prefix is unchanged,
//!   because a cut keeps an ancestor path and the preamble is fixed for the
//!   epoch.
//! - **Removed entries** take their thinking with them. It is no longer sent.
//! - **Copies** never replay thinking ([`provenance`]). Their text and tool
//!   calls remain. Thinking produced after a copy was produced with the copy
//!   already stripped, so the run stays unbroken.
//! - **A new epoch** makes every entry a copy, so no thinking from the
//!   previous epoch is replayed. A changed preamble starts a new epoch (spec
//!   4.3), which is why a change to `system` or `tools` never invalidates
//!   thinking that is still sent. The harness chooses hosted, local or no
//!   `web_search` for each request, and that choice follows the same rule:
//!   it stays as it was while a request replays thinking, and a choice that
//!   is no longer allowed starts a new epoch.
//!
//! The model crate refuses a copy that stands in an open tool round (spec
//! 4.5), so a copy never replaces an assistant turn whose calls are still
//! unanswered. A new epoch can start once they are answered and before
//! Claude continues, as when the user enters plan mode during a tool loop.
//! The loop's own thinking is then omitted too. The API accepts that, but
//! it serves the request with thinking off if the model has a thinking
//! budget. [2]
//!
//! [1]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks
//! [2]: https://platform.claude.com/docs/en/build-with-claude/extended-thinking/reference
//! [`lower`]: crate::lower::lower

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::BuildHasher;

use verona_content::block::ContentBlock;
use verona_content::item::{Item, Role};
use verona_model::cut::{LegalCut, ProtocolRules, protocol_group};
use verona_model::entry::ContextEntry;
use verona_model::id::{EntryId, EpochId, ProtocolGroupId};
use verona_provider::request::Provenance;
use verona_types::{ANTHROPIC_NAMESPACE, ToolCallId};

/// What each context entry lowers to: the item it contributes to a request.
///
/// The cut rules judge a sequence by its lowered form, because the entry
/// that answers a call may be one whose content is only known at lowering,
/// such as a scope result's projection.
pub trait EntryContent {
    /// The item `entry` lowers to, or `None` when it lowers to nothing, as a
    /// host-only scope marker does. A `scope_result` for a scope entered
    /// through a tool call lowers to a user item holding that call's
    /// `tool_result` (spec 13.2).
    fn item(&self, entry: &ContextEntry) -> Option<Cow<'_, Item>>;
}

impl<S: BuildHasher> EntryContent for HashMap<EntryId, Item, S> {
    fn item(&self, entry: &ContextEntry) -> Option<Cow<'_, Item>> {
        self.get(&entry.id()).map(Cow::Borrowed)
    }
}

/// The Messages API's rule for when a protocol group is complete, for
/// [`LegalCut::validate`].
///
/// ```
/// use std::collections::HashMap;
/// use verona_provider_anthropic::cuts::MessagesRules;
///
/// let content = HashMap::new();
/// let rules = MessagesRules::new(&content);
/// # let _ = rules;
/// ```
#[derive(Debug)]
pub struct MessagesRules<'a, C: ?Sized> {
    content: &'a C,
}

impl<'a, C: EntryContent + ?Sized> MessagesRules<'a, C> {
    /// Rules that read each entry's lowered item from `content`.
    #[must_use]
    pub const fn new(content: &'a C) -> Self {
        Self { content }
    }
}

impl<C: EntryContent + ?Sized> ProtocolRules for MessagesRules<'_, C> {
    fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
        let items: Vec<_> = sequence
            .iter()
            .filter_map(|entry| {
                self.content
                    .item(entry)
                    .map(|item| (protocol_group(entry), item))
            })
            .collect();
        group_complete_in(
            group,
            items.iter().map(|(group, item)| (*group, item.as_ref())),
        )
    }
}

/// Checks one protocol group in a materialized sequence. An entry such as a
/// scope trace can supply several items with different archived group ids.
#[must_use]
pub fn group_complete_in<'a>(
    group: ProtocolGroupId,
    sequence: impl IntoIterator<Item = (Option<ProtocolGroupId>, &'a Item)>,
) -> bool {
    let items: Vec<_> = sequence
        .into_iter()
        .filter(|(_, item)| !item.content.iter().all(lowers_to_nothing))
        .collect();
    let members = || {
        items
            .iter()
            .enumerate()
            .filter(|(_, (g, _))| *g == Some(group))
            .map(|(at, (_, item))| (at, *item))
    };
    let calls: Vec<_> = members()
        .filter(|(_, item)| item.role == Role::Assistant)
        .flat_map(|(at, item)| item.tool_calls().map(move |call| (at, &call.id)))
        .collect();
    if members()
        .flat_map(|(_, item)| item.tool_results())
        .any(|result| !calls.iter().any(|(_, id)| **id == result.call_id))
    {
        return false;
    }
    let sequence: Vec<_> = items.iter().map(|(_, item)| *item).collect();
    calls.iter().all(|&(at, call_id)| {
        let answers = sequence
            .iter()
            .flat_map(|item| item.tool_results())
            .filter(|result| &result.call_id == call_id)
            .count();
        answers == 1 && answered_next(&sequence, at).contains(&call_id)
    })
}

/// Whether a selected trace can stand as a self-contained sequence of
/// native calls and observations under Messages adjacency and identity rules.
#[must_use]
pub fn trace_rounds_complete(items: &[&Item]) -> bool {
    let items: Vec<_> = items
        .iter()
        .copied()
        .filter(|item| !item.content.iter().all(lowers_to_nothing))
        .collect();
    let mut calls = std::collections::HashSet::new();
    let mut results = std::collections::HashSet::new();
    for (at, item) in items.iter().enumerate() {
        for call in item.tool_calls() {
            if item.role != Role::Assistant
                || !calls.insert(&call.id)
                || !answered_next(&items, at).contains(&&call.id)
            {
                return false;
            }
        }
        for result in item.tool_results() {
            if item.role != Role::User || !results.insert(&result.call_id) {
                return false;
            }
        }
    }
    calls == results
}

/// Whether lowering always drops `block`, wherever it stands: empty text,
/// which the API rejects (`crate::lower`). Adjacency is judged on the blocks
/// that are sent, so a dropped block neither starts a message nor counts as
/// content ahead of a `tool_result`.
pub(crate) fn lowers_to_nothing(block: &ContentBlock) -> bool {
    matches!(block, ContentBlock::Text(text) if text.text.is_empty())
}

/// The call ids answered, validly placed, by the user message that follows
/// the assistant message holding the item at `call_at`.
///
/// Consecutive items with the same role lower to one message, and items and
/// blocks that lower to nothing are skipped (`crate::lower`). A `tool_result` that comes
/// after other content in its message does not count, and neither does
/// anything after a system item, which ends the assistant message without a
/// user message to answer it.
fn answered_next<'a>(items: &[&'a Item], call_at: usize) -> Vec<&'a ToolCallId> {
    let mut answered = Vec::new();
    let mut in_results = false;
    let mut after_other = false;
    for item in items.iter().skip(call_at + 1) {
        match item.role {
            Role::Assistant if !in_results => {}
            Role::Assistant | Role::System => break,
            Role::User => {
                in_results = true;
                for block in item
                    .content
                    .iter()
                    .filter(|block| !lowers_to_nothing(block))
                {
                    match block {
                        ContentBlock::ToolResult(result) if !after_other => {
                            answered.push(&result.call_id);
                        }
                        _ => after_other = true,
                    }
                }
            }
        }
    }
    answered
}

/// Whether an entry's provider-bound blocks may be replayed in a request for
/// `epoch` (spec 4.5): only from an original entry in that epoch.
///
/// This is the caller's half of the replay rule; [`crate::lower`] applies the
/// other half, whether the model can read the block.
#[must_use]
pub fn provenance(entry: &ContextEntry, epoch: EpochId) -> Provenance {
    if entry.base.is_copy() || entry.base.epoch_id != epoch {
        Provenance::Copy
    } else {
        Provenance::Original
    }
}

/// Whether `item` holds thinking that only this provider can replay: a
/// reasoning block or a native block (such as redacted thinking) bound to
/// it.
#[must_use]
pub fn holds_bound_thinking(item: &Item) -> bool {
    item.content.iter().any(|block| {
        let binding = match block {
            ContentBlock::Reasoning(reasoning) => reasoning.binding.as_ref(),
            ContentBlock::Opaque(opaque) => opaque.binding.as_ref(),
            _ => None,
        };
        binding.is_some_and(|binding| binding.provider == *ANTHROPIC_NAMESPACE)
    })
}

/// What a cut does to the Claude thinking in the live context (spec 4.5).
///
/// The costs here are the ones a relief policy trades against, and are
/// recorded on the transition (spec 4.5, 17).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningEffect {
    /// Retained entries whose thinking is still replayed. Their prefix is
    /// unchanged, so the thinking stays valid.
    pub kept: Vec<EntryId>,
    /// Removed entries whose thinking is no longer sent.
    pub removed: Vec<EntryId>,
    /// Added copies whose original held thinking. A copy replays none of it.
    pub omitted_in_copies: Vec<EntryId>,
}

impl ReasoningEffect {
    /// Whether the cut loses no thinking at all.
    #[must_use]
    pub fn loses_nothing(&self) -> bool {
        self.removed.is_empty() && self.omitted_in_copies.is_empty()
    }
}

/// What `cut` does to the Claude thinking in the live context.
///
/// `epoch` is the epoch the next request is for. Entries whose thinking is
/// already not replayed, such as earlier copies, appear in no list.
#[must_use]
pub fn reasoning_effect<C: EntryContent + ?Sized>(
    cut: &LegalCut,
    epoch: EpochId,
    content: &C,
) -> ReasoningEffect {
    let thinks = |entry: &ContextEntry| {
        content
            .item(entry)
            .is_some_and(|item| holds_bound_thinking(&item))
    };
    let replayed = |entry: &&ContextEntry| provenance(entry, epoch) == Provenance::Original;
    ReasoningEffect {
        kept: cut
            .basis()
            .entries()
            .into_iter()
            .filter(replayed)
            .filter(|entry| thinks(entry))
            .map(ContextEntry::id)
            .collect(),
        removed: cut
            .removed()
            .into_iter()
            .filter(replayed)
            .filter(|entry| thinks(entry))
            .map(ContextEntry::id)
            .collect(),
        omitted_in_copies: cut
            .added()
            .iter()
            .filter(|entry| entry.base.is_copy() && thinks(entry))
            .map(ContextEntry::id)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use verona_content::block::{ProviderBinding, ReasoningBlock, ToolCallBlock, ToolResultBlock};
    use verona_model::cut::CutError;
    use verona_model::entry::{EntryBase, EntryBody, Retention};
    use verona_model::id::{AttemptId, IdGen, ObjectRef, SequentialIdGen};
    use verona_model::refs::{EntryRef, EventRef};
    use verona_model::tree::{EntryTree, Path};
    use verona_provider::request::{CanonicalRequest, RequestItem};

    use super::*;
    use crate::lower::lower;

    const MODEL: &str = "claude-opus-5-5";

    /// One epoch's entry tree and what each entry lowers to.
    struct Fixture {
        ids: SequentialIdGen,
        epoch: EpochId,
        defined_by: EventRef,
        tree: EntryTree,
        content: HashMap<EntryId, Item>,
    }

    impl Fixture {
        fn new() -> Self {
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
                tree: EntryTree::new(epoch),
                content: HashMap::new(),
            }
        }

        fn entry(&self, body: EntryBody) -> ContextEntry {
            ContextEntry {
                base: EntryBase {
                    id: self.ids.next_id(),
                    epoch_id: self.epoch,
                    parent: None,
                    retention: Retention::Region,
                    derived_from: vec![],
                    defined_by: self.defined_by,
                },
                body,
            }
        }

        fn group(&self) -> ProtocolGroupId {
            self.ids.next_id()
        }

        fn attempt(&self) -> AttemptId {
            self.ids.next_id()
        }

        /// A content entry that lowers to `item`.
        fn content(&mut self, item: Item, group: Option<ProtocolGroupId>) -> ContextEntry {
            let entry = self.entry(EntryBody::Content {
                content_ref: ObjectRef::of(b"content"),
                source_refs: vec![],
                origin_attempt_id: None,
                protocol_group_id: group,
            });
            self.content.insert(entry.id(), item);
            entry
        }

        fn user(&mut self, text: &str) -> ContextEntry {
            self.content(Item::text(Role::User, text), None)
        }

        /// An assistant response that thinks and calls each of `calls`.
        fn calls(&mut self, group: ProtocolGroupId, calls: &[&str]) -> ContextEntry {
            let mut blocks = vec![thinking()];
            blocks.extend(
                calls
                    .iter()
                    .map(|id| ToolCallBlock::new(*id, "read", json!({})).into()),
            );
            self.content(Item::assistant(blocks), Some(group))
        }

        fn answer(&mut self, group: ProtocolGroupId, call: &str) -> ContextEntry {
            self.content(result_item(call), Some(group))
        }

        fn open(&self, attempt_id: AttemptId) -> ContextEntry {
            self.entry(EntryBody::ScopeOpen { attempt_id })
        }

        /// A scope result that answers the call that entered the scope.
        fn result(&mut self, attempt: AttemptId, call: &str) -> ContextEntry {
            let entry = self.entry(EntryBody::ScopeResult {
                represented_attempt_id: attempt,
                outcome_id: self.ids.next_id(),
                projection_id: self.ids.next_id(),
            });
            self.content.insert(entry.id(), result_item(call));
            entry
        }

        fn copy(&mut self, original: &ContextEntry) -> ContextEntry {
            let mut copy = self.entry(original.body.clone());
            copy.base.derived_from = vec![EntryRef {
                session_id: self.defined_by.session_id,
                entry_id: original.id(),
            }];
            if let Some(item) = self.content.get(&original.id()).cloned() {
                self.content.insert(copy.id(), item);
            }
            copy
        }

        fn grow(&mut self, from: &Path, entries: Vec<ContextEntry>) -> Path {
            let entries = link(entries, from.head_id());
            self.tree.extend(from, entries).unwrap()
        }

        fn cut(
            &self,
            from: &Path,
            after: Option<EntryId>,
            added: Vec<ContextEntry>,
        ) -> Result<LegalCut, CutError> {
            LegalCut::validate(
                &self.tree,
                from,
                after,
                link(added, after),
                &MessagesRules::new(&self.content),
            )
        }

        /// The request for `path`, followed by a user turn so that it is
        /// ready for a model call.
        fn request(&self, path: &Path) -> CanonicalRequest {
            let mut request = CanonicalRequest::new(MODEL);
            for entry in path.entries() {
                if let Some(item) = self.content.item(entry) {
                    let mut lowered = RequestItem::new(entry.id().to_string(), item.into_owned());
                    lowered.provenance = provenance(entry, self.epoch);
                    request.items.push(lowered);
                }
            }
            request.items.push(RequestItem::new(
                "next-turn",
                Item::text(Role::User, "Go on."),
            ));
            request
        }

        /// Applies `cut` and checks that its result lowers cleanly.
        fn apply(&mut self, cut: LegalCut) -> Path {
            let path = self.tree.cut_and_extend(cut).unwrap();
            if let Err(rejection) = lower(&self.request(&path)) {
                panic!("the context after a legal cut must lower: {rejection}");
            }
            path
        }
    }

    fn link(mut entries: Vec<ContextEntry>, after: Option<EntryId>) -> Vec<ContextEntry> {
        let mut parent = after;
        for entry in &mut entries {
            entry.base.parent = parent;
            parent = Some(entry.id());
        }
        entries
    }

    fn thinking() -> ContentBlock {
        ReasoningBlock {
            native: None,
            text: "Reading first.".to_owned(),
            summary: vec![],
            signature: Some("sig".to_owned()),
            encrypted: None,
            item_id: None,
            binding: Some(ProviderBinding::provider(ANTHROPIC_NAMESPACE.clone())),
        }
        .into()
    }

    fn result_item(call: &str) -> Item {
        Item::user(vec![
            ToolResultBlock::new(call, vec![ContentBlock::text("ok")]).into(),
        ])
    }

    #[test]
    fn a_cut_between_a_call_and_its_result_is_refused() {
        let mut f = Fixture::new();
        let g = f.group();
        let user = f.user("Read a.rs.");
        let call = f.calls(g, &["toolu_1"]);
        let call_id = call.id();
        let answer = f.answer(g, "toolu_1");
        let live = f.grow(&Path::empty(f.epoch), vec![user, call, answer]);
        assert_eq!(
            f.cut(&live, Some(call_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
    }

    #[test]
    fn a_cut_between_the_results_of_one_round_is_refused() {
        let mut f = Fixture::new();
        let g = f.group();
        let call = f.calls(g, &["toolu_1", "toolu_2"]);
        let first = f.answer(g, "toolu_1");
        let first_id = first.id();
        let second = f.answer(g, "toolu_2");
        let live = f.grow(&Path::empty(f.epoch), vec![call, first, second]);
        assert_eq!(
            f.cut(&live, Some(first_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
    }

    #[test]
    fn a_cut_at_a_turn_boundary_is_allowed() {
        let mut f = Fixture::new();
        let (g1, g2) = (f.group(), f.group());
        let user = f.user("Read a.rs.");
        let user_id = user.id();
        let call = f.calls(g1, &["toolu_1"]);
        let answer = f.answer(g1, "toolu_1");
        let answer_id = answer.id();
        let reply = f.content(Item::text(Role::Assistant, "Done."), None);
        let reply_id = reply.id();
        let again = f.user("Now b.rs.");
        let call2 = f.calls(g2, &["toolu_2"]);
        let answer2 = f.answer(g2, "toolu_2");
        let live = f.grow(
            &Path::empty(f.epoch),
            vec![user, call, answer, reply, again, call2, answer2],
        );
        for after in [Some(answer_id), Some(user_id), Some(reply_id), None] {
            let cut = f.cut(&live, after, vec![]).unwrap();
            f.apply(cut);
        }
    }

    #[test]
    fn a_result_that_does_not_follow_its_call_does_not_complete_it() {
        // A user message between the call and its result breaks adjacency.
        let mut f = Fixture::new();
        let g = f.group();
        let call = f.calls(g, &["toolu_1"]);
        let call_id = call.id();
        let answer = f.answer(g, "toolu_1");
        let live = f.grow(&Path::empty(f.epoch), vec![call, answer]);
        let interjection = f.user("Wait.");
        let answer = f.answer(g, "toolu_1");
        assert_eq!(
            f.cut(&live, Some(call_id), vec![interjection, answer])
                .unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
    }

    #[test]
    fn a_scope_entered_by_a_call_lowers_cleanly_at_every_step() {
        // Spec 13.2: the opening acknowledgment answers the entering call
        // while the scope is open, and the result answers it after.
        let mut f = Fixture::new();
        let (g, a, retry) = (f.group(), f.attempt(), f.attempt());
        let user = f.user("Fix the bug.");
        let call = f.calls(g, &["toolu_read", "toolu_enter"]);
        let read = f.answer(g, "toolu_read");
        let read_id = read.id();
        let open = f.open(a);
        let open_id = open.id();
        let ack = f.answer(g, "toolu_enter");
        let work = f.content(Item::text(Role::Assistant, "Looking."), None);
        let live = f.grow(
            &Path::empty(f.epoch),
            vec![user, call, read, open, ack, work],
        );
        let ack_id = live.parent().head_id();
        assert!(lower(&f.request(&live)).is_ok(), "open scope lowers");

        // The resume point is the last entry before the marker.
        assert_eq!(
            live.stack().unwrap().top().unwrap().resume_point,
            Some(read_id)
        );

        // Dropping the acknowledgment without an answer is refused, whether
        // the marker stays or goes.
        for after in [Some(read_id), Some(open_id)] {
            assert_eq!(
                f.cut(&live, after, vec![]).unwrap_err(),
                CutError::DividesProtocolGroup { group: g }
            );
        }
        // So is answering the call twice.
        let twice = f.result(a, "toolu_enter");
        assert_eq!(
            f.cut(&live, ack_id, vec![twice]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );

        // A rewind within the attempt keeps the acknowledgment.
        let rewind = f.cut(&live, ack_id, vec![]).unwrap();
        f.apply(rewind);

        // A retry: a fresh marker and acknowledgment.
        let (open2, ack2) = (f.open(retry), f.answer(g, "toolu_enter"));
        let retried = f.cut(&live, Some(read_id), vec![open2, ack2]).unwrap();
        assert_eq!(retried.stack().attempt_ids(), [retry]);
        f.apply(retried);

        // A finish: the scope result answers the call.
        let result = f.result(a, "toolu_enter");
        let finished = f.cut(&live, Some(read_id), vec![result]).unwrap();
        assert!(finished.stack().is_empty());
        let after = f.apply(finished);

        // And the result cannot then be cut away on its own.
        assert_eq!(
            f.cut(&after, Some(read_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
    }

    #[test]
    fn blocks_that_lowering_drops_do_not_break_adjacency() {
        // Empty text lowers to nothing, so a result after it still answers
        // the call. Judging otherwise would call this group incomplete, and
        // a cut that removes only its answer would then pass unchecked.
        let mut f = Fixture::new();
        let (g, a) = (f.group(), f.attempt());
        let call = f.calls(g, &["toolu_enter"]);
        let call_id = call.id();
        let empty = f.content(Item::user(vec![ContentBlock::text("")]), None);
        let result = f.result(a, "toolu_enter");
        let live = f.grow(&Path::empty(f.epoch), vec![call, empty, result]);
        assert!(lower(&f.request(&live)).is_ok(), "the live context lowers");
        assert_eq!(
            f.cut(&live, Some(call_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );

        // The same holds for empty text inside the answering item.
        let mut f = Fixture::new();
        let g = f.group();
        let call = f.calls(g, &["toolu_1"]);
        let call_id = call.id();
        let answer = f.content(
            Item::user(vec![
                ContentBlock::text(""),
                ToolResultBlock::new("toolu_1", vec![ContentBlock::text("ok")]).into(),
            ]),
            None,
        );
        let live = f.grow(&Path::empty(f.epoch), vec![call, answer]);
        assert!(lower(&f.request(&live)).is_ok(), "the live context lowers");
        assert_eq!(
            f.cut(&live, Some(call_id), vec![]).unwrap_err(),
            CutError::DividesProtocolGroup { group: g }
        );
    }

    #[test]
    fn a_copy_never_stands_in_an_open_round() {
        let mut f = Fixture::new();
        let g = f.group();
        let user = f.user("Read a.rs.");
        let user_id = user.id();
        let call = f.calls(g, &["toolu_1"]);
        let live = f.grow(&Path::empty(f.epoch), vec![user, call.clone()]);
        let copy = f.copy(&call);
        assert!(matches!(
            f.cut(&live, Some(user_id), vec![copy]).unwrap_err(),
            CutError::CopyInOpenGroup { group, .. } if group == g
        ));
    }

    #[test]
    fn a_cut_keeps_retained_thinking_and_says_what_it_loses() {
        let mut f = Fixture::new();
        let (g1, g2) = (f.group(), f.group());
        let user = f.user("Read a.rs.");
        let first = f.calls(g1, &["toolu_1"]);
        let first_id = first.id();
        let first_answer = f.answer(g1, "toolu_1");
        let kept_answer = first_answer.id();
        let second = f.calls(g2, &["toolu_2"]);
        let second_id = second.id();
        let second_answer = f.answer(g2, "toolu_2");
        let live = f.grow(
            &Path::empty(f.epoch),
            vec![
                user,
                first,
                first_answer,
                second.clone(),
                second_answer.clone(),
            ],
        );

        // Cut back past the second round and carry copies of it.
        let added = vec![f.copy(&second), f.copy(&second_answer)];
        let copied = added[0].id();
        let cut = f.cut(&live, Some(kept_answer), added).unwrap();
        let effect = reasoning_effect(&cut, f.epoch, &f.content);
        assert_eq!(effect.kept, [first_id]);
        assert_eq!(effect.removed, [second_id]);
        assert_eq!(effect.omitted_in_copies, [copied]);
        assert!(!effect.loses_nothing());

        // Only the retained original's thinking is replayed.
        let path = f.apply(cut);
        let lowered = lower(&f.request(&path)).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&lowered.body).unwrap();
        let thinking: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().unwrap())
            .filter(|block| block["type"] == "thinking")
            .collect();
        assert_eq!(thinking.len(), 1);
    }

    #[test]
    fn a_cut_after_the_head_loses_nothing() {
        let mut f = Fixture::new();
        let g = f.group();
        let call = f.calls(g, &["toolu_1"]);
        let answer = f.answer(g, "toolu_1");
        let live = f.grow(&Path::empty(f.epoch), vec![call, answer]);
        let cut = f.cut(&live, live.head_id(), vec![]).unwrap();
        assert!(reasoning_effect(&cut, f.epoch, &f.content).loses_nothing());
    }

    #[test]
    fn only_originals_in_the_current_epoch_replay_bound_content() {
        let mut f = Fixture::new();
        let original = f.user("Hi.");
        let copy = f.copy(&original);
        assert_eq!(provenance(&original, f.epoch), Provenance::Original);
        assert_eq!(provenance(&copy, f.epoch), Provenance::Copy);
        let later: EpochId = f.ids.next_id();
        assert_eq!(provenance(&original, later), Provenance::Copy);
    }
}
