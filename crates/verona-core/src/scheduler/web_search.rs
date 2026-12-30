//! Keep `web_search` as it was while a request replays reasoning (#1204).
//!
//! The epoch's preamble freezes the host's search routes
//! ([`Registration`](verona_tools_web::search::Registration)). Each request
//! offers one of them, or none, as the permission mode, the rules and the
//! model allow. Some providers bind reasoning to the `tools` sent before it
//! (spec 4.5), so a request never replays bound content that was produced
//! under another offer:
//!
//! - While a request has bound content to replay, it keeps the offer that
//!   the content was produced under, even when hosted search has since become
//!   available. Accepting a plan therefore changes nothing in the middle of a
//!   tool loop, and neither does resuming a session with a newer model table.
//! - An offer that can no longer be made, such as hosted search after the
//!   user enters plan mode, starts a new epoch, as any other change to the
//!   preamble does (spec 4.3). The epoch holds copies, which replay no bound
//!   content.
//! - A request with no bound content to replay chooses again.
//!
//! A frozen request is not chosen again, but it can wait before it is sent,
//! also inside the adapter. [`AgentLoop::search_withdrawn`] checks it once
//! more before each send, and then after each command until its answer starts
//! (#1222).
//!
//! The edit tools follow the same rule (#1217). [`AgentLoop::select_tools`]
//! chooses both, so a request that needs a new epoch for either starts one.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use serde::Deserialize;
use serde_json::Value;
use verona_content::block::ContentBlock;
use verona_content::item::Role;
use verona_model::apply::Payload;
use verona_model::entry::EntryBody;
use verona_model::epoch::EpochReason;
use verona_model::event::Attribution;
use verona_model::id::{EntryId, InvocationId, SessionId};
use verona_model::invocation::InvocationInput;
use verona_model::policy::TransitionCost;
use verona_model::rebuild::{Disposition, Dropped, Method, Rebuild, Style, rebuild};
use verona_model::refs::{ActorRef, EntryRef, SourceRef};
use verona_model::revision::{Trigger, TriggerKind};
use verona_model::rewind::copy_of;
use verona_model::state::SessionState;
use verona_model::transition::{NewEntry, TransitionError};
use verona_permissions::matcher::Matcher;
use verona_prompt::notices::Notice;
use verona_provider::adapter::WireDialect;
use verona_provider::request::{CanonicalRequest, Provenance, ToolSpec};
use verona_roles::resolve::Resolution;
use verona_types::{AdapterId, BindingNamespace, BuiltinTool, PermissionMode};

use super::ScheduleError;
use crate::controls::read_object;
use crate::inputs::{Incoming, ready_for_notice};
use crate::r#loop::{AgentLoop, LoopError};
use crate::prepare::{BuiltRequest, PrepareInput, omitted_blocks};
use crate::roles::RoleProvider;
use crate::scope_tools::materialize::StoreMaterializer;
use crate::session::{EventDraft, Session};

/// The `web_search` that a request offers, from the narrowest offer to the
/// widest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Offer {
    /// The request has no `web_search`.
    Absent,
    /// The harness's own function.
    Local,
    /// The provider's server tool.
    Hosted,
}

impl Offer {
    pub(super) fn of(request: &CanonicalRequest) -> Self {
        let tools = &request.preamble.tools;
        match tools
            .iter()
            .find(|tool| tool.spec.name() == BuiltinTool::WebSearch.name())
        {
            None => Self::Absent,
            Some(tool) => match tool.spec {
                ToolSpec::Function { .. } => Self::Local,
                ToolSpec::Native { .. } => Self::Hosted,
            },
        }
    }
}

/// The tools of a stored request body, in any dialect's form.
#[derive(Deserialize)]
pub(super) struct SentTools {
    #[serde(default)]
    tools: Vec<Value>,
}

impl SentTools {
    pub(super) fn offer(&self) -> Offer {
        // Messages dates the type of its hosted tool, and Responses does not.
        let hosted = |tool: &Value| {
            tool["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with(BuiltinTool::WebSearch.name()))
        };
        let named = |function: &Value| function["name"] == BuiltinTool::WebSearch.name();
        // Chat Completions nests the function, and Gemini a list of them.
        let local = |tool: &Value| {
            named(tool)
                || named(&tool["function"])
                || tool["functionDeclarations"]
                    .as_array()
                    .is_some_and(|functions| functions.iter().any(named))
        };
        if self.tools.iter().any(hosted) {
            Offer::Hosted
        } else if self.tools.iter().any(local) {
            Offer::Local
        } else {
            Offer::Absent
        }
    }
}

/// What each invocation was sent with. An invocation that is not recorded here
/// is read from its stored objects, once.
#[derive(Debug)]
pub(crate) struct Sent<T>(Mutex<BTreeMap<InvocationId, T>>);

impl<T> Default for Sent<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Copy> Sent<T> {
    pub(super) fn record(&self, invocation: InvocationId, sent: T) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(invocation, sent);
    }

    fn get(&self, invocation: InvocationId) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&invocation)
            .copied()
    }

    /// What `invocation` was sent with, from `read` if it is not known yet.
    pub(super) fn get_or_read(
        &self,
        invocation: InvocationId,
        read: impl FnOnce() -> Result<T, LoopError>,
    ) -> Result<T, LoopError> {
        if let Some(sent) = self.get(invocation) {
            return Ok(sent);
        }
        let sent = read()?;
        self.record(invocation, sent);
        Ok(sent)
    }
}

/// What a request needs before it can go out with the tools chosen for it.
#[derive(Debug)]
pub(crate) enum ToolChange {
    /// It would replay bound content under other tools, so it needs a new
    /// epoch.
    Epoch(ChangedTools),
    /// It would continue a turn that the provider paused for hosted search,
    /// so it needs a user turn (#1222).
    PausedTurn,
}

/// A request that would replay bound content under other tools.
#[derive(Debug)]
pub(crate) struct ChangedTools {
    cost: TransitionCost,
    dialect: WireDialect,
}

impl AgentLoop {
    /// Chooses the tools of `built` that can differ between the requests of
    /// an epoch: the edit tools and `web_search`. Returns the change to make
    /// first when `built` must not be sent with them.
    pub(crate) fn select_tools(
        &self,
        built: &mut BuiltRequest,
        input: &PrepareInput<'_>,
        choice: &Resolution,
        provider: &RoleProvider,
        state: &SessionState,
    ) -> Result<Option<ToolChange>, LoopError> {
        let adapter = provider.adapter.info();
        let dialect = provider.adapter.dialect(&built.request.model);
        let replayed = replayed(built, &dialect.extras_key(&adapter.id), state);
        // The edit tools come first, because `offer_edit_tools` rebuilds the
        // whole list.
        let edits_match = self.select_edit_tools(built, &replayed)?;
        let search_matches = self.select_web_search(built, input, &adapter.id, &replayed)?;
        if edits_match && search_matches {
            let paused = self.setup.preamble.web_search.is_some()
                && Offer::of(&built.request) != Offer::Hosted
                && self.ends_in_hosted_turn(built, state)?;
            return Ok(paused.then_some(ToolChange::PausedTurn));
        }
        let preamble = input.epoch.preamble_ref;
        let dropped = strip_bound(built, input.session_id);
        // This estimate is only for the record. An adapter can refuse these
        // items, for example while they end with a paused turn. The estimate
        // then counts every block. If the next request is refused too, that
        // failure is reported.
        let omitted = omitted_blocks(&mut built.request, &*provider.adapter).unwrap_or_default();
        let estimate = self.input_estimate(
            &built.request,
            &omitted,
            &choice.provider,
            &adapter,
            preamble,
            false,
        )?;
        Ok(Some(ToolChange::Epoch(ChangedTools {
            cost: TransitionCost {
                tokens_billed_again: estimate.estimated.get(),
                bound_content_dropped: dropped,
            },
            dialect,
        })))
    }

    /// Chooses the `web_search` that `built` offers. Returns whether each
    /// invocation in `replayed` had the same offer.
    fn select_web_search(
        &self,
        built: &mut BuiltRequest,
        input: &PrepareInput<'_>,
        adapter: &AdapterId,
        replayed: &[&InvocationInput],
    ) -> Result<bool, LoopError> {
        let Some(search) = self.setup.preamble.web_search else {
            return Ok(true);
        };
        let mut earlier = BTreeSet::new();
        for sent in replayed {
            earlier.insert(self.sent_offer(sent)?);
        }
        let narrowest = earlier.first().copied();
        if !self.setup.tools.contains(BuiltinTool::WebSearch.name())
            || narrowest == Some(Offer::Absent)
        {
            built
                .request
                .preamble
                .tools
                .retain(|tool| tool.spec.name() != BuiltinTool::WebSearch.name());
        } else {
            let permitted = search.hosted()
                && narrowest != Some(Offer::Local)
                && self.permits_hosted_search()?;
            search.select(&mut built.request, adapter, permitted);
        }
        let offer = Offer::of(&built.request);
        self.search_offers.record(input.invocation_id, offer);
        Ok(earlier.iter().all(|sent| *sent == offer))
    }

    /// Whether the permission mode and the rules allow the provider to search.
    fn permits_hosted_search(&self) -> Result<bool, LoopError> {
        if self.permission_mode()? == PermissionMode::Plan {
            return Ok(false);
        }
        let paths = self.tool_paths().map_err(ScheduleError::from)?;
        let matcher = Matcher::new(&self.tool_rules()?, self.rule_path_bases(paths.as_deref()))
            .map_err(ScheduleError::from)?;
        Ok(matcher.permits_hosted(BuiltinTool::WebSearch.name()))
    }

    /// Whether the frozen request of `invocation` offers hosted search that
    /// is no longer allowed. It must not be sent then. If the request offers
    /// hosted search, this first applies the commands that have arrived.
    pub(crate) fn search_withdrawn(&mut self, invocation: InvocationId) -> Result<bool, LoopError> {
        if self.search_offers.get(invocation) != Some(Offer::Hosted) {
            return Ok(false);
        }
        self.steering.drain(&mut self.session, Some(invocation));
        Ok(!self.steering.interrupted() && !self.permits_hosted_search()?)
    }

    /// Whether `built` ends with the output of a request that offered hosted
    /// search. The loop continues such a turn only when the provider paused it.
    fn ends_in_hosted_turn(
        &self,
        built: &BuiltRequest,
        state: &SessionState,
    ) -> Result<bool, LoopError> {
        let last = built.request.items.last().zip(built.item_entries.last());
        let Some((_, entry)) = last.filter(|(item, _)| item.item.role == Role::Assistant) else {
            return Ok(false);
        };
        let Some(input) = producer(state, *entry) else {
            return Ok(false);
        };
        // A notice cannot follow a call that still has no result. Lowering
        // refuses such a request and names the call.
        Ok(self.sent_offer(input)? == Offer::Hosted && ready_for_notice(&self.session)?)
    }

    /// Ends a turn that the provider paused for hosted search, with a notice
    /// that says so. Without hosted search the provider cannot continue it,
    /// and some models accept no request that ends with an assistant turn.
    fn end_paused_turn(&mut self) -> Result<(), LoopError> {
        let notice = Notice::Reminder {
            text: PAUSED_TURN.into(),
        };
        let input = Incoming::notice(notice).map_err(ScheduleError::SearchNotice)?;
        self.session.queue_input(&input)?;
        self.session.include_queued_messages()?;
        Ok(())
    }

    fn sent_offer(&self, input: &InvocationInput) -> Result<Offer, LoopError> {
        self.search_offers.get_or_read(input.invocation_id, || {
            let sent: SentTools = read_object(&self.session, input.request_ref)?;
            Ok(sent.offer())
        })
    }

    /// Makes `change`, so the next request can be sent with its tools.
    pub(crate) fn apply_tool_change(&mut self, change: ToolChange) -> Result<(), LoopError> {
        match change {
            ToolChange::Epoch(change) => self.start_epoch_for(change),
            ToolChange::PausedTurn => self.end_paused_turn(),
        }
    }

    /// Starts an epoch that holds a copy of every live entry, so the next
    /// request replays no bound content and can offer other tools. The stored
    /// preamble holds every search route and every edit tool, so it carries
    /// over.
    fn start_epoch_for(&mut self, change: ChangedTools) -> Result<(), LoopError> {
        let session = &self.session;
        let state = session.state();
        // The controls that the next request is prepared under.
        let control = state.controls.revision.or(state.session.created_by);
        let at = session.event_ref(session.next_id());
        let (layout, dropped) = copied_layout(session)?;
        let transition = rebuild(
            state,
            Rebuild {
                from_revision: state.head_revision_id.ok_or(LoopError::EmptyContext)?,
                to_epoch: session.next_id(),
                revision_id: session.next_id(),
                preamble_ref: session.epoch().ok_or(LoopError::NoEpoch)?.preamble_ref,
                reason: EpochReason::PreambleChange,
                style: Style::Selective,
                layout,
                dropped,
                opened: Vec::new(),
                closed: Vec::new(),
                decision: None,
                trigger: Trigger {
                    kind: TriggerKind::Other("preamble_change".into()),
                    evidence: control.into_iter().collect(),
                },
                focus_ref: None,
                cost: change.cost,
                defined_by: at,
            },
            &StoreMaterializer::new(session.store())
                .with_state(state)
                .with_dialect(change.dialect)
                .cut_rules(),
        )?;
        let mut draft = EventDraft::new(
            at.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(transition)),
        )
        .attributed(Attribution {
            attempt_id: self.top_attempt()?,
            ..Attribution::default()
        });
        draft.caused_by.extend(control);
        self.session.commit(vec![draft])?;
        Ok(())
    }
}

/// Removes the bound content that a new epoch no longer sends. Returns the
/// entries that would have replayed some.
fn strip_bound(built: &mut BuiltRequest, session_id: SessionId) -> Vec<EntryRef> {
    let mut dropped = Vec::new();
    for (item, entry) in built.request.items.iter_mut().zip(&built.item_entries) {
        let content = &mut item.item.content;
        if item.provenance == Provenance::Original
            && content.iter().any(ContentBlock::is_provider_bound)
        {
            dropped.push(EntryRef {
                session_id,
                entry_id: *entry,
            });
        }
        content.retain(|block| !block.is_provider_bound());
    }
    dropped
}

/// The inputs of the invocations that produced the bound content which
/// `built` replays to `reader`.
fn replayed<'a>(
    built: &BuiltRequest,
    reader: &BindingNamespace,
    state: &'a SessionState,
) -> Vec<&'a InvocationInput> {
    let model = &built.request.model;
    let items = built.request.items.iter().zip(&built.item_entries);
    items
        .filter(|(item, _)| {
            item.provenance == Provenance::Original
                && item.item.content.iter().any(|block| {
                    block
                        .binding()
                        .is_some_and(|binding| binding.readable_by(reader, model))
                })
        })
        .filter_map(|(_, entry)| producer(state, *entry))
        .collect()
}

/// The input of the invocation whose output `entry` holds.
fn producer(state: &SessionState, entry: EntryId) -> Option<&InvocationInput> {
    let entry = state.context.tree_containing(entry)?.get(entry)?;
    let EntryBody::Content { source_refs, .. } = &entry.body else {
        return None;
    };
    source_refs.iter().find_map(|source| {
        let SourceRef::Invocation { invocation_id } = source else {
            return None;
        };
        Some(&state.invocations.get(*invocation_id)?.input)
    })
}

const PAUSED_TURN: &str = "Hosted web search is no longer available. A search that was still waiting did not run. Continue with the tools you have.";

type Layout = (Vec<(NewEntry, Method)>, Vec<Dropped>);

/// A copy of every live entry, for a selective rebuild (spec 10.3), and the
/// scope markers it leaves out.
///
/// A rebuild has one opening marker for each open attempt. An attempt that
/// succeeded another gets its marker where the first attempt of the chain
/// opened. Its region then still holds the earlier work and the answer to
/// the call that entered the scope.
fn copied_layout(session: &Session) -> Result<Layout, LoopError> {
    let context = &session.state().context;
    let path = context.head().ok_or(LoopError::NoEpoch)?;
    let tree = context.tree().ok_or(LoopError::NoEpoch)?;
    let stack = context.stack()?;
    let copy = |entry| copy_of(session.id(), entry, session.next_id());
    // Each opening marker on the path starts one level of the stack.
    let mut frames = stack.frames().iter();
    let mut layout = Vec::new();
    let mut dropped = Vec::new();
    for entry in path.entries() {
        if entry.body.is_scope_marker() && !stack.frames().iter().any(|f| f.marker == entry.id()) {
            dropped.push(Dropped {
                entry: EntryRef {
                    session_id: session.id(),
                    entry_id: entry.id(),
                },
                disposition: Disposition::Superseded,
            });
        }
        let copied = match entry.body {
            EntryBody::ScopeOpen { .. } => {
                let frame = frames.next().ok_or(TransitionError::NoEpoch)?;
                let marker = tree.get(frame.marker).ok_or(TransitionError::NoEpoch)?;
                NewEntry {
                    body: EntryBody::ScopeOpen {
                        attempt_id: frame.attempt_id,
                    },
                    ..copy(marker)
                }
            }
            EntryBody::ScopeSuccession { .. } => continue,
            EntryBody::Content { .. }
            | EntryBody::Capability { .. }
            | EntryBody::ScopeResult { .. } => copy(entry),
        };
        layout.push((copied, Method::Copy));
    }
    Ok((layout, dropped))
}
