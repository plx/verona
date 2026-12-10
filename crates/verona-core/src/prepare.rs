//! Prepare an invocation: select the context, lower it, and freeze the input.
//!
//! Owned by #100. Spec section 13.
//!
//! Preparing an invocation turns the live path of an epoch into the exact
//! request for one inference, and records it before anything is sent:
//!
//! 1. **Select.** [`build_request`] walks the path from the root and builds a
//!    [`CanonicalRequest`]: the epoch's [`RequestPreamble`] (system blocks,
//!    then tool definitions in registry order), then one item for every
//!    entry that has model-visible content, then the [`ModelConfig`]. Each
//!    item's [`ProviderSourceRef`] is its entry's id ([`entry_source`]), so
//!    the adapter's source map leads back to entries.
//! 2. **Hooks.** [`PrepareHooks`] places cache breakpoints, given the resume
//!    points of the open attempts, and checks that the request fits. A
//!    request that does not fit is a preparation failure (spec 13.2).
//! 3. **Lower.** The adapter's [`ProviderAdapter::lower`] produces the exact
//!    body, a source map, and the transformations it made.
//! 4. **Freeze.** [`prepare`] stores the body bytes, the source map, the
//!    model configuration, and the transformations as objects, and builds
//!    the [`InvocationInput`] that names them.
//!
//! The result is a [`PreparedInvocation`]. Its only journal payload is
//! `invocation.prepared`: a prepared request is never recorded as received
//! by a model (invariant 15). Dispatch intent, dispatch, and the response are
//! later events.
//!
//! # How entries lower (spec 13.2)
//!
//! - **Scope markers** (`scope_open`, `scope_succession`) are host-only
//!   structure and are removed.
//! - **Content** lowers to the [`Item`] its content object holds, through
//!   [`Materialize::content`]. An opening acknowledgment is ordinary content
//!   whose item is the tool result for the call that entered the scope.
//! - **Scope results** lower through [`Materialize::scope_result`], which
//!   expands the selected projection and says how it is placed
//!   ([`ResultLowering`]): as the tool result for the entering call, or, for
//!   a scope with no call to answer, as an item placed by policy.
//! - **Capabilities** lower through [`Materialize::capability`], which maps
//!   them to the provider's mechanism. By default they add no item.
//!
//! An item is a copy ([`Provenance::Copy`]) when its entry is a copy or
//! belongs to another epoch, so the adapter omits its provider-bound blocks
//! (spec 4.5). Those omissions are recorded in
//! [`InvocationInput::omitted_bound_content`].
//!
//! [`ProviderSourceRef`]: verona_provider::request::SourceRef
//! [`Provenance::Copy`]: verona_provider::request::Provenance::Copy

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::Item;
use verona_context::cache::{CachePlan, CachePolicy, Placement};
use verona_model::apply::Payload;
use verona_model::entry::{CapabilityAction, ContextEntry, EntryBody};
use verona_model::epoch::Epoch;
use verona_model::id::{
    AttemptId, EntryId, InvocationId, ObjectRef, OutcomeId, ProjectionId, RevisionId, Seq,
    SessionId,
};
use verona_model::invocation::InvocationInput;
use verona_model::refs::{EntryRef, EventRef, SourceRef};
use verona_model::tree::{Path, StackError};
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::{Capabilities, Change, LoweredRequest, ProviderAdapter};
use verona_provider::error::LowerError;
use verona_provider::request::{
    CanonicalRequest, ModelId, OutputLimits, Preamble, ReasoningControls, RequestItem,
    SourceRef as ProviderSourceRef, SystemBlock, ToolChoice, ToolDefinition,
};
use verona_store::objects::{Digest, MediaType, ObjectError, ObjectStore};
use verona_tools::registry::ToolRegistry;

/// The request source reference for a context entry: the entry id's text
/// form.
#[must_use]
pub fn entry_source(id: EntryId) -> ProviderSourceRef {
    ProviderSourceRef::new(id.to_string())
}

/// The entry a request source reference names, if it names one. Preamble
/// sources name no entry.
#[must_use]
pub fn entry_of(source: &ProviderSourceRef) -> Option<EntryId> {
    source.as_str().parse().ok()
}

/// The preamble of an epoch, in request form: system blocks, then tool
/// definitions in registry order (spec 4.3).
///
/// It is fixed for the life of an epoch. Its stored form, the JSON of the
/// inner [`Preamble`], is the object the epoch's `preamble_ref` names, and
/// [`prepare`] checks the two agree.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestPreamble(pub Preamble);

impl RequestPreamble {
    /// The preamble for an assembled system prompt and a tool registry.
    ///
    /// System block `i` has the source `preamble:system:<i>`, and each tool
    /// the source `preamble:tool:<name>`.
    #[must_use]
    pub fn assemble(prompt: &SystemPrompt, tools: &ToolRegistry) -> Self {
        let system = prompt
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| {
                SystemBlock::new(format!("preamble:system:{index}"), block.text.clone())
            })
            .collect();
        let tools = tools
            .definitions()
            .into_iter()
            .map(|tool| {
                ToolDefinition::function(
                    format!("preamble:tool:{}", tool.name),
                    tool.name,
                    tool.description,
                    tool.input_schema,
                )
            })
            .collect();
        Self(Preamble { system, tools })
    }

    /// The bytes the preamble is stored as.
    ///
    /// # Errors
    ///
    /// When the preamble cannot be encoded.
    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(&self.0)
    }

    /// The reference of the stored preamble: what an epoch's `preamble_ref`
    /// holds.
    ///
    /// # Errors
    ///
    /// When the preamble cannot be encoded.
    pub fn object_ref(&self) -> Result<ObjectRef, serde_json::Error> {
        self.to_bytes().map(|bytes| ObjectRef::of(&bytes))
    }

    /// Stores the preamble and returns its reference.
    ///
    /// # Errors
    ///
    /// When the preamble cannot be encoded or the store fails.
    pub fn store(&self, store: &dyn ObjectStore) -> Result<ObjectRef, PrepareError> {
        let bytes = self.to_bytes().map_err(PrepareError::Encode)?;
        put(store, &MediaType::JSON, &bytes)
    }

    /// The names of the declared tools, in order.
    pub fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.0.tools.iter().map(|tool| tool.spec.name())
    }
}

/// The request parameters outside the model-visible prefix: model, effort,
/// limits, tool choice, and provider extras (spec 4.3). They can change
/// between invocations of one epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// The model to invoke.
    pub model: ModelId,
    /// Reasoning controls. `None` leaves the provider's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningControls>,
    /// Limits on the response.
    #[serde(default)]
    pub output: OutputLimits,
    /// Whether and which tool the model must call.
    #[serde(default)]
    pub tool_choice: ToolChoice,
    /// Whether the model may call several tools in one turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Provider-specific request fields, keyed by provider name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<String, Map<String, Value>>,
}

impl ModelConfig {
    /// A configuration for `model` with provider defaults for everything
    /// else.
    #[must_use]
    pub fn new(model: impl Into<ModelId>) -> Self {
        Self {
            model: model.into(),
            reasoning: None,
            output: OutputLimits::default(),
            tool_choice: ToolChoice::default(),
            parallel_tool_calls: None,
            extras: BTreeMap::new(),
        }
    }

    fn apply_to(&self, request: &mut CanonicalRequest) {
        request.model = self.model.clone();
        request.reasoning = self.reasoning;
        request.output = self.output.clone();
        request.tool_choice = self.tool_choice.clone();
        request.parallel_tool_calls = self.parallel_tool_calls;
        request.extras = self.extras.clone();
    }
}

/// The object `model_config_ref` names: the configuration, and the headers
/// the adapter made part of the request's meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenModelConfig {
    /// The configuration the request was built with.
    #[serde(flatten)]
    pub config: ModelConfig,
    /// The adapter's semantic headers, such as an API version. Never
    /// credentials.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
}

/// A scope-result entry's fields, as [`Materialize::scope_result`] receives
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeResultRef {
    /// The closed attempt the result stands for.
    pub represented_attempt_id: AttemptId,
    /// The attempt's outcome.
    pub outcome_id: OutcomeId,
    /// The projection of the outcome that is shown.
    pub projection_id: ProjectionId,
}

/// How a scope result is placed in the request (spec 13.2).
#[derive(Debug, Clone, PartialEq)]
pub enum ResultLowering {
    /// The model entered the scope through a tool call, and the projection
    /// is the result for that call.
    AnswersCall {
        /// The entering call's id.
        call_id: String,
        /// The expanded projection.
        content: Vec<ContentBlock>,
        /// Whether the result reports a failure.
        is_error: bool,
    },
    /// The scope has no call to answer (the harness or the user opened it,
    /// or it was proposed through inline markup), so policy chose this item.
    Placed(Item),
}

impl ResultLowering {
    fn into_item(self) -> Item {
        match self {
            Self::AnswersCall {
                call_id,
                content,
                is_error,
            } => {
                let mut result = ToolResultBlock::new(call_id, content);
                result.is_error = is_error;
                Item::user(vec![result.into()])
            }
            Self::Placed(item) => item,
        }
    }
}

/// Why an entry could not be materialized.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MaterializeError(pub String);

/// Turns entries into request items: the `materialize` step of spec 13.2.
///
/// The engine implements this over its object store and outcome records.
/// [`load_item`] reads a content object stored as an [`Item`].
pub trait Materialize {
    /// The item a content entry shows.
    ///
    /// # Errors
    ///
    /// When the content object cannot be read.
    fn content(
        &self,
        entry: &ContextEntry,
        content_ref: &ObjectRef,
    ) -> Result<Item, MaterializeError>;

    /// The item a scope-result entry shows: its selected projection,
    /// expanded, and how it is placed.
    ///
    /// # Errors
    ///
    /// When the projection cannot be read or rendered.
    fn scope_result(
        &self,
        entry: &ContextEntry,
        result: ScopeResultRef,
    ) -> Result<ResultLowering, MaterializeError>;

    /// The item a capability entry adds, if it adds one (spec 11.1). The
    /// default adds none: the capability reaches the model another way, such
    /// as the epoch's tool set.
    ///
    /// # Errors
    ///
    /// When the capability cannot be read.
    fn capability(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        capability_ref: &ObjectRef,
    ) -> Result<Option<Item>, MaterializeError> {
        let _ = (entry, action, capability_ref);
        Ok(None)
    }
}

/// Reads a content object stored as the JSON of an [`Item`].
///
/// # Errors
///
/// When the object is missing, corrupt, or not an item.
pub fn load_item(
    store: &dyn ObjectStore,
    content_ref: &ObjectRef,
) -> Result<Item, MaterializeError> {
    let object = store
        .get(&Digest::from_bytes(*content_ref.digest()))
        .map_err(|error| MaterializeError(error.to_string()))?;
    serde_json::from_slice(&object.bytes).map_err(|error| MaterializeError(error.to_string()))
}

/// The request fails the fit check (spec 13.2, section 10).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct FitFailure {
    /// Why the request does not fit.
    pub reason: String,
}

/// Hooks run on the built request before it is lowered.
///
/// Cache placement (#99) and the fit check (#98) plug in here. The defaults
/// place no breakpoints and accept every request.
pub trait PrepareHooks {
    /// Places cache breakpoints on `request`.
    ///
    /// `resume_points` are the indices of the items at the resume points of
    /// the open attempts, outermost first: natural places for cache marks,
    /// since folds cut back to them (spec 13.2).
    fn place_cache_breakpoints(
        &self,
        request: &mut CanonicalRequest,
        resume_points: &[usize],
        capabilities: &Capabilities,
    ) {
        let _ = (request, resume_points, capabilities);
    }

    /// Checks that `request` fits the model.
    ///
    /// # Errors
    ///
    /// When it does not fit. Preparation then fails and nothing is stored.
    fn check_fit(
        &self,
        request: &CanonicalRequest,
        capabilities: &Capabilities,
    ) -> Result<(), FitFailure> {
        let _ = (request, capabilities);
        Ok(())
    }
}

/// Hooks that do nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl PrepareHooks for NoHooks {}

/// Hooks that place cache breakpoints with [`verona_context::cache`] (#99).
///
/// The resume points of the open attempts are the stable boundaries, and the
/// previous turn's plan, when given, keeps earlier marks in place. The policy
/// follows the model's capabilities, so a model without prompt caching gets
/// no breakpoints. The plan placed is kept for the next turn: read it with
/// [`CachePlacement::into_plan`].
#[derive(Debug, Default)]
pub struct CachePlacement<'a> {
    previous: Option<&'a CachePlan>,
    plan: RefCell<Option<CachePlan>>,
}

impl<'a> CachePlacement<'a> {
    /// Placement with no previous turn.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Placement that compares with the previous turn's plan.
    #[must_use]
    pub fn with_previous(mut self, previous: &'a CachePlan) -> Self {
        self.previous = Some(previous);
        self
    }

    /// The plan placed, once preparation has run the hook.
    #[must_use]
    pub fn into_plan(self) -> Option<CachePlan> {
        self.plan.into_inner()
    }
}

impl PrepareHooks for CachePlacement<'_> {
    fn place_cache_breakpoints(
        &self,
        request: &mut CanonicalRequest,
        resume_points: &[usize],
        capabilities: &Capabilities,
    ) {
        let boundaries: Vec<ProviderSourceRef> = resume_points
            .iter()
            .filter_map(|&index| request.items.get(index))
            .map(|item| item.source.clone())
            .collect();
        let policy = CachePolicy::from_capabilities(capabilities);
        let plan = {
            let placement = Placement::new(request).with_boundaries(&boundaries);
            match self.previous {
                Some(previous) => placement.with_previous(previous).place(&policy),
                None => placement.place(&policy),
            }
        };
        plan.apply(request);
        *self.plan.borrow_mut() = Some(plan);
    }
}

/// Why an invocation could not be prepared. Nothing was sent.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    /// The path belongs to another epoch.
    #[error("the path is in epoch {path}, not {epoch}")]
    ForeignPath {
        /// The path's epoch.
        path: verona_model::id::EpochId,
        /// The epoch being prepared for.
        epoch: verona_model::id::EpochId,
    },
    /// The preamble is not the one the epoch recorded.
    #[error("the preamble is {actual}, but the epoch recorded {expected}")]
    PreambleMismatch {
        /// The epoch's `preamble_ref`.
        expected: ObjectRef,
        /// The given preamble's reference.
        actual: ObjectRef,
    },
    /// The path's attempt stack cannot be derived.
    #[error("the path's attempt stack is invalid: {0}")]
    Stack(#[from] StackError),
    /// An entry could not be materialized.
    #[error("entry {entry} could not be materialized: {error}")]
    Materialize {
        /// The entry.
        entry: EntryId,
        /// Why.
        error: MaterializeError,
    },
    /// The request does not fit.
    #[error("the request does not fit: {0}")]
    Fit(#[from] FitFailure),
    /// The adapter could not produce a valid request.
    #[error("the adapter could not lower the request: {0}")]
    Lower(#[from] LowerError),
    /// A frozen object could not be encoded.
    #[error("could not encode a frozen object: {0}")]
    Encode(#[source] serde_json::Error),
    /// The object store failed.
    #[error("could not store a frozen object: {0}")]
    Store(#[from] ObjectError),
}

/// What one invocation is prepared from.
#[derive(Debug, Clone, Copy)]
pub struct PrepareInput<'a> {
    /// The session.
    pub session_id: SessionId,
    /// The invocation's id.
    pub invocation_id: InvocationId,
    /// The context revision the path was selected from.
    pub context_revision_id: RevisionId,
    /// The last event available to this preparation.
    pub observed_through_seq: Seq,
    /// The control revision the request is prepared under (spec 12.1).
    pub control_revision_ref: &'a EventRef,
    /// The epoch.
    pub epoch: &'a Epoch,
    /// The epoch's preamble.
    pub preamble: &'a RequestPreamble,
    /// The live path: the selected context.
    pub path: &'a Path,
    /// The request parameters.
    pub config: &'a ModelConfig,
}

/// A built request and what preparing it needs to know about the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltRequest {
    /// The canonical request.
    pub request: CanonicalRequest,
    /// The entries that produced items, in order, one per item.
    pub item_entries: Vec<EntryId>,
    /// The sources of the included content, in order, without repeats.
    pub included_source_refs: Vec<SourceRef>,
    /// Item indices at the resume points of the open attempts.
    pub resume_points: Vec<usize>,
}

/// Builds the canonical request for `input`: the select step.
///
/// # Errors
///
/// When the path is not the epoch's, its stack cannot be derived, or an
/// entry cannot be materialized.
pub fn build_request(
    input: &PrepareInput<'_>,
    materializer: &dyn Materialize,
) -> Result<BuiltRequest, PrepareError> {
    let epoch_id = input.epoch.id;
    if input.path.epoch_id() != epoch_id {
        return Err(PrepareError::ForeignPath {
            path: input.path.epoch_id(),
            epoch: epoch_id,
        });
    }
    let stack = input.path.stack()?;

    let mut request = CanonicalRequest::new(input.config.model.clone());
    request.preamble = input.preamble.0.clone();
    input.config.apply_to(&mut request);

    let mut item_entries = Vec::new();
    let mut included = Included::default();
    // How many items the path had produced after each entry.
    let mut items_through: BTreeMap<EntryId, usize> = BTreeMap::new();

    for entry in input.path.entries() {
        let failed = |error| PrepareError::Materialize {
            entry: entry.id(),
            error,
        };
        let item = match &entry.body {
            EntryBody::ScopeOpen { .. } | EntryBody::ScopeSuccession { .. } => None,
            EntryBody::Content {
                content_ref,
                source_refs,
                ..
            } => {
                let item = materializer.content(entry, content_ref).map_err(failed)?;
                Some((item, source_refs.as_slice()))
            }
            EntryBody::ScopeResult {
                represented_attempt_id,
                outcome_id,
                projection_id,
            } => {
                let result = ScopeResultRef {
                    represented_attempt_id: *represented_attempt_id,
                    outcome_id: *outcome_id,
                    projection_id: *projection_id,
                };
                let lowering = materializer.scope_result(entry, result).map_err(failed)?;
                Some((lowering.into_item(), &[][..]))
            }
            EntryBody::Capability {
                action,
                capability_ref,
            } => materializer
                .capability(entry, *action, capability_ref)
                .map_err(failed)?
                .map(|item| (item, &[][..])),
        };
        if let Some((item, sources)) = item {
            let source = entry_source(entry.id());
            let copy = entry.base.is_copy() || entry.base.epoch_id != epoch_id;
            request.items.push(if copy {
                RequestItem::copy(source, item)
            } else {
                RequestItem::new(source, item)
            });
            item_entries.push(entry.id());
            included.push(SourceRef::Entry {
                entry: EntryRef {
                    session_id: input.session_id,
                    entry_id: entry.id(),
                },
            });
            for source in sources {
                included.push(source.clone());
            }
        }
        items_through.insert(entry.id(), request.items.len());
    }

    let resume_points = stack
        .frames()
        .iter()
        .filter_map(|frame| frame.resume_point)
        .filter_map(|entry| items_through.get(&entry).copied())
        .filter_map(|count| count.checked_sub(1))
        .collect();

    Ok(BuiltRequest {
        request,
        item_entries,
        included_source_refs: included.refs,
        resume_points,
    })
}

/// Source references in first-seen order, without repeats.
#[derive(Default)]
struct Included {
    refs: Vec<SourceRef>,
}

impl Included {
    fn push(&mut self, source: SourceRef) {
        if !self.refs.contains(&source) {
            self.refs.push(source);
        }
    }
}

/// An invocation prepared and frozen, not yet sent.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedInvocation {
    /// The frozen input, as the `invocation.prepared` event records it.
    pub input: InvocationInput,
    /// The canonical request that was lowered.
    pub request: CanonicalRequest,
    /// The lowered request. Its body is the object `input.request_ref`
    /// names. Pass it to the adapter's `stream` to dispatch.
    pub lowered: LoweredRequest,
}

impl PreparedInvocation {
    /// The journal payload that records the preparation. Recording it says
    /// only that the input was frozen; it never says a model received it.
    #[must_use]
    pub fn payload(&self) -> Payload {
        Payload::InvocationPrepared(self.input.clone())
    }

    /// The entry the body part at `pointer` came from, if it came from one.
    #[must_use]
    pub fn entry_at(&self, pointer: &str) -> Option<EntryId> {
        self.lowered
            .source_map
            .resolve(pointer)
            .and_then(|mapping| entry_of(&mapping.source))
    }
}

/// Prepares one invocation: selects the context, runs the hooks, lowers the
/// request, and freezes the input.
///
/// Every frozen object is stored before this returns, so the input can be
/// recorded before anything is sent. Nothing is sent here.
///
/// # Errors
///
/// A [`PrepareError`] when no valid request can be produced. Objects stored
/// before a later failure stay in the store; they are content-addressed and
/// unreferenced.
pub fn prepare(
    input: &PrepareInput<'_>,
    materializer: &dyn Materialize,
    hooks: &dyn PrepareHooks,
    adapter: &dyn ProviderAdapter,
    store: &dyn ObjectStore,
) -> Result<PreparedInvocation, PrepareError> {
    let preamble_ref = input.preamble.object_ref().map_err(PrepareError::Encode)?;
    if preamble_ref != input.epoch.preamble_ref {
        return Err(PrepareError::PreambleMismatch {
            expected: input.epoch.preamble_ref,
            actual: preamble_ref,
        });
    }

    let BuiltRequest {
        mut request,
        item_entries,
        included_source_refs,
        resume_points,
    } = build_request(input, materializer)?;

    let capabilities = adapter.capabilities(&request.model);
    hooks.place_cache_breakpoints(&mut request, &resume_points, &capabilities);
    hooks.check_fit(&request, &capabilities)?;

    let lowered = adapter.lower(&request)?;

    let entry_ref = |entry_id| EntryRef {
        session_id: input.session_id,
        entry_id,
    };
    let cache_marks = request
        .items
        .iter()
        .zip(&item_entries)
        .filter(|(item, _)| item.cache_breakpoint.is_some())
        .map(|(_, entry)| entry_ref(*entry))
        .collect();
    let mut seen = BTreeSet::new();
    let omitted_bound_content = lowered
        .transformations
        .iter()
        .filter(|change| matches!(change.change, Change::OmittedBound))
        .filter_map(|change| entry_of(&change.source))
        .filter(|entry| seen.insert(*entry))
        .map(entry_ref)
        .collect();

    let request_ref = put(store, &MediaType::JSON, &lowered.body)?;
    let source_map_ref = put_json(store, &lowered.source_map)?;
    let model_config_ref = put_json(
        store,
        &FrozenModelConfig {
            config: input.config.clone(),
            headers: lowered.headers.clone(),
        },
    )?;
    let reported_transformations_ref = if lowered.transformations.is_empty() {
        None
    } else {
        Some(put_json(store, &lowered.transformations)?)
    };

    let frozen = InvocationInput {
        invocation_id: input.invocation_id,
        context_revision_id: input.context_revision_id,
        epoch_id: input.epoch.id,
        preamble_ref,
        observed_through_seq: input.observed_through_seq,
        included_source_refs,
        control_revision_ref: *input.control_revision_ref,
        adapter_id: lowered.adapter.id.clone(),
        adapter_version: lowered.adapter.version.clone(),
        model_config_ref,
        request_ref,
        source_map_ref: Some(source_map_ref),
        omitted_bound_content,
        cache_marks: Some(cache_marks),
        reported_transformations_ref,
    };

    Ok(PreparedInvocation {
        input: frozen,
        request,
        lowered,
    })
}

fn put(
    store: &dyn ObjectStore,
    media_type: &MediaType,
    bytes: &[u8],
) -> Result<ObjectRef, PrepareError> {
    let outcome = store.put(media_type, bytes)?;
    Ok(ObjectRef::from_digest(*outcome.meta.digest.as_bytes()))
}

fn put_json(store: &dyn ObjectStore, value: &impl Serialize) -> Result<ObjectRef, PrepareError> {
    let bytes = serde_json::to_vec(value).map_err(PrepareError::Encode)?;
    put(store, &MediaType::JSON, &bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;
    use verona_content::block::{ReasoningBlock, ToolCallBlock};
    use verona_content::item::Role;
    use verona_model::entry::{EntryBase, Retention};
    use verona_model::epoch::EpochReason;
    use verona_model::id::{EpochId, EventId, IdGen, SequentialIdGen};
    use verona_model::invocation::{DispatchStatus, InvocationRecord};
    use verona_model::tree::EntryTree;
    use verona_provider::adapter::{CancelToken, Credentials};
    use verona_provider::request::CacheBreakpoint;
    use verona_store::objects::MemoryObjectStore;
    use verona_testkit::scripted::{Script, ScriptedProvider, Turn, collect};

    use super::*;

    /// A session under construction: one epoch, its tree, and the items
    /// content entries show.
    struct Fixture {
        ids: SequentialIdGen,
        session_id: SessionId,
        epoch: Epoch,
        tree: EntryTree,
        path: Path,
        preamble: RequestPreamble,
        store: MemoryObjectStore,
        results: HashMap<AttemptId, ResultLowering>,
    }

    impl Materialize for Fixture {
        fn content(
            &self,
            _entry: &ContextEntry,
            content_ref: &ObjectRef,
        ) -> Result<Item, MaterializeError> {
            load_item(&self.store, content_ref)
        }

        fn scope_result(
            &self,
            _entry: &ContextEntry,
            result: ScopeResultRef,
        ) -> Result<ResultLowering, MaterializeError> {
            self.results
                .get(&result.represented_attempt_id)
                .cloned()
                .ok_or_else(|| MaterializeError("no projection".into()))
        }
    }

    impl Fixture {
        fn new() -> Self {
            let ids = SequentialIdGen::new();
            let session_id: SessionId = ids.next_id();
            let epoch_id: EpochId = ids.next_id();
            let mut preamble = RequestPreamble::default();
            preamble
                .0
                .system
                .push(SystemBlock::new("preamble:system:0", "You are terse."));
            preamble.0.tools.push(ToolDefinition::function(
                "preamble:tool:enter",
                "enter",
                "Open a scope.",
                json!({"type": "object"}),
            ));
            let store = MemoryObjectStore::new();
            let preamble_ref = preamble.store(&store).expect("store preamble");
            let defined_by = EventRef {
                session_id,
                event_id: ids.next_id::<EventId>(),
            };
            let epoch = Epoch {
                id: epoch_id,
                session_id,
                preamble_ref,
                reason: EpochReason::SessionStart,
                rebuilt_from: None,
                defined_by,
            };
            let tree = EntryTree::new(epoch_id);
            let path = tree.root();
            Self {
                ids,
                session_id,
                epoch,
                tree,
                path,
                preamble,
                store,
                results: HashMap::new(),
            }
        }

        fn base(&self, derived_from: Vec<EntryRef>) -> EntryBase {
            EntryBase {
                id: self.ids.next_id(),
                epoch_id: self.epoch.id,
                parent: self.path.head_id(),
                retention: Retention::Region,
                derived_from,
                defined_by: EventRef {
                    session_id: self.session_id,
                    event_id: self.ids.next_id(),
                },
            }
        }

        fn push(&mut self, entry: ContextEntry) -> EntryId {
            let id = entry.id();
            self.path = self
                .tree
                .extend(&self.path, vec![entry])
                .expect("extend the path");
            id
        }

        fn content_from(&mut self, item: &Item, derived_from: Vec<EntryRef>) -> EntryId {
            let bytes = serde_json::to_vec(item).expect("encode item");
            let content_ref = put(&self.store, &MediaType::JSON, &bytes).expect("store item");
            let entry = ContextEntry {
                base: self.base(derived_from),
                body: EntryBody::Content {
                    content_ref,
                    source_refs: vec![SourceRef::External {
                        locator: "test".into(),
                        digest: None,
                    }],
                    origin_attempt_id: None,
                    protocol_group_id: None,
                },
            };
            self.push(entry)
        }

        fn add(&mut self, item: &Item) -> EntryId {
            self.content_from(item, Vec::new())
        }

        fn open(&mut self) -> AttemptId {
            let attempt_id = self.ids.next_id();
            let entry = ContextEntry {
                base: self.base(Vec::new()),
                body: EntryBody::ScopeOpen { attempt_id },
            };
            self.push(entry);
            attempt_id
        }

        fn rewind_to(&mut self, head: EntryId) {
            self.path = self.tree.path_to(Some(head)).expect("entry in tree");
        }

        fn result(&mut self, attempt: AttemptId, lowering: ResultLowering) -> EntryId {
            self.results.insert(attempt, lowering);
            let entry = ContextEntry {
                base: self.base(Vec::new()),
                body: EntryBody::ScopeResult {
                    represented_attempt_id: attempt,
                    outcome_id: self.ids.next_id(),
                    projection_id: self.ids.next_id(),
                },
            };
            self.push(entry)
        }

        fn prepare_with(
            &self,
            hooks: &dyn PrepareHooks,
            adapter: &dyn ProviderAdapter,
        ) -> Result<PreparedInvocation, PrepareError> {
            let control = EventRef {
                session_id: self.session_id,
                event_id: self.ids.next_id(),
            };
            let config = ModelConfig::new("scripted-model");
            let input = PrepareInput {
                session_id: self.session_id,
                invocation_id: self.ids.next_id(),
                context_revision_id: self.ids.next_id(),
                observed_through_seq: Seq::new(7),
                control_revision_ref: &control,
                epoch: &self.epoch,
                preamble: &self.preamble,
                path: &self.path,
                config: &config,
            };
            prepare(&input, self, hooks, adapter, &self.store)
        }
    }

    fn enter_call() -> Item {
        Item::assistant(vec![
            ToolCallBlock::new("call_enter", "enter", json!({"goal": "fix it"})).into(),
        ])
    }

    fn ack() -> Item {
        Item::user(vec![
            ToolResultBlock::new("call_enter", vec![ContentBlock::text("Scope s1 open.")]).into(),
        ])
    }

    /// `user, call(enter), open(A), ack(A), work(A)`.
    fn open_scope() -> (Fixture, EntryId, AttemptId) {
        let mut fixture = Fixture::new();
        fixture.add(&Item::text(Role::User, "Fix the bug."));
        let call = fixture.add(&enter_call());
        let attempt = fixture.open();
        fixture.add(&ack());
        fixture.add(&Item::text(Role::Assistant, "Looking."));
        (fixture, call, attempt)
    }

    fn scripted() -> ScriptedProvider {
        ScriptedProvider::new(Script::new().turn(Turn::new().text("Done.")))
    }

    #[tokio::test]
    async fn frozen_bytes_equal_what_the_adapter_received() {
        let (fixture, _, _) = open_scope();
        let provider = scripted();
        let prepared = fixture.prepare_with(&NoHooks, &provider).expect("prepare");

        let stream = provider.stream(
            prepared.lowered.clone(),
            Credentials::None,
            CancelToken::new(),
        );
        collect(stream).await.expect("scripted response");

        let received = provider.requests();
        assert_eq!(received.len(), 1);
        let frozen = load_object(&fixture.store, &prepared.input.request_ref);
        assert_eq!(frozen, received[0].body.to_vec());
        assert_eq!(
            provider.canonical_requests(),
            std::slice::from_ref(&prepared.request)
        );
        assert_eq!(prepared.input.adapter_id, received[0].adapter.id);
        assert_eq!(prepared.input.adapter_version, received[0].adapter.version);
    }

    #[test]
    fn markers_are_removed_and_the_ack_answers_the_entering_call() {
        let (fixture, _, _) = open_scope();
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        let roles: Vec<Role> = prepared
            .request
            .items
            .iter()
            .map(|item| item.item.role)
            .collect();
        assert_eq!(
            roles,
            [Role::User, Role::Assistant, Role::User, Role::Assistant]
        );
        assert_eq!(prepared.request.validate(), Ok(()));
        assert_eq!(prepared.request.preamble, fixture.preamble.0);
        assert_eq!(fixture.path.len(), 5);
    }

    #[test]
    fn the_source_map_resolves_every_item_to_an_entry() {
        let (fixture, _, _) = open_scope();
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        assert_eq!(
            prepared.lowered.unaccounted_sources(&prepared.request),
            Vec::<&ProviderSourceRef>::new()
        );
        for item in &prepared.request.items {
            let entry = entry_of(&item.source).expect("an item names an entry");
            assert!(fixture.path.contains(entry));
            let mut mappings = prepared.lowered.source_map.locate(&item.source).peekable();
            assert!(mappings.peek().is_some(), "{} is unmapped", item.source);
            for mapping in mappings {
                assert_eq!(prepared.entry_at(&mapping.pointer), Some(entry));
            }
        }
        let stored: verona_provider::adapter::SourceMap = serde_json::from_slice(&load_object(
            &fixture.store,
            &prepared.input.source_map_ref.expect("source map stored"),
        ))
        .expect("decode source map");
        assert_eq!(stored, prepared.lowered.source_map);
    }

    #[test]
    fn the_input_records_what_was_included() {
        let (fixture, _, _) = open_scope();
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        let input = &prepared.input;
        assert_eq!(input.epoch_id, fixture.epoch.id);
        assert_eq!(input.preamble_ref, fixture.epoch.preamble_ref);
        assert_eq!(input.observed_through_seq, Seq::new(7));
        let entries: Vec<EntryId> = input
            .included_source_refs
            .iter()
            .filter_map(|source| match source {
                SourceRef::Entry { entry } => Some(entry.entry_id),
                _ => None,
            })
            .collect();
        let items: Vec<EntryId> = prepared
            .request
            .items
            .iter()
            .filter_map(|item| entry_of(&item.source))
            .collect();
        assert_eq!(entries, items);
        assert!(input.included_source_refs.contains(&SourceRef::External {
            locator: "test".into(),
            digest: None,
        }));
        assert_eq!(input.omitted_bound_content, Vec::<EntryRef>::new());
        assert_eq!(input.cache_marks, Some(Vec::new()));
        let config: FrozenModelConfig =
            serde_json::from_slice(&load_object(&fixture.store, &input.model_config_ref))
                .expect("decode config");
        assert_eq!(config.config, ModelConfig::new("scripted-model"));
    }

    #[test]
    fn a_prepared_request_is_recorded_only_as_prepared() {
        let (fixture, _, _) = open_scope();
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        let Payload::InvocationPrepared(input) = prepared.payload() else {
            panic!("expected invocation.prepared");
        };
        let record = InvocationRecord::prepared(input);
        assert_eq!(record.status, DispatchStatus::Prepared);
        assert!(!record.accepted);
        assert!(record.output_ref.is_none());
    }

    #[test]
    fn after_closure_the_result_answers_the_entering_call() {
        let (mut fixture, call, attempt) = open_scope();
        fixture.rewind_to(call);
        let result = fixture.result(
            attempt,
            ResultLowering::AnswersCall {
                call_id: "call_enter".into(),
                content: vec![ContentBlock::text("Fixed.")],
                is_error: false,
            },
        );
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        assert_eq!(prepared.request.validate(), Ok(()));
        let last = prepared.request.items.last().expect("items");
        assert_eq!(entry_of(&last.source), Some(result));
        let answered: Vec<&str> = last
            .item
            .tool_results()
            .map(|result| result.call_id.as_str())
            .collect();
        assert_eq!(answered, ["call_enter"]);
    }

    #[test]
    fn a_scope_with_no_call_places_its_result_by_policy() {
        let mut fixture = Fixture::new();
        fixture.add(&Item::text(Role::User, "Go."));
        let before = fixture.path.head_id().expect("head");
        let attempt = fixture.open();
        fixture.add(&Item::text(Role::Assistant, "Working."));
        fixture.rewind_to(before);
        fixture.result(
            attempt,
            ResultLowering::Placed(Item::text(Role::User, "The scope finished.")),
        );
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        let texts: Vec<Role> = prepared
            .request
            .items
            .iter()
            .map(|item| item.item.role)
            .collect();
        assert_eq!(texts, [Role::User, Role::User]);
    }

    #[test]
    fn copies_are_marked_so_bound_content_is_not_replayed() {
        let mut fixture = Fixture::new();
        let thought = Item::assistant(vec![
            ReasoningBlock::default().into(),
            ContentBlock::text("Hi."),
        ]);
        fixture.add(&Item::text(Role::User, "Hello."));
        let original = fixture.add(&thought);
        fixture.add(&Item::text(Role::User, "Again."));
        let original_ref = EntryRef {
            session_id: fixture.session_id,
            entry_id: original,
        };
        let copy = fixture.content_from(&thought, vec![original_ref]);
        let prepared = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        let provenance = |id| {
            prepared
                .request
                .item(&entry_source(id))
                .map(|item| item.provenance)
        };
        assert_eq!(
            provenance(original),
            Some(verona_provider::request::Provenance::Original)
        );
        assert_eq!(
            provenance(copy),
            Some(verona_provider::request::Provenance::Copy)
        );
    }

    /// Puts a breakpoint at every resume point, and refuses requests with
    /// more items than a limit.
    struct Hooks {
        max_items: usize,
    }

    impl PrepareHooks for Hooks {
        fn place_cache_breakpoints(
            &self,
            request: &mut CanonicalRequest,
            resume_points: &[usize],
            _capabilities: &Capabilities,
        ) {
            for &index in resume_points {
                request.items[index].cache_breakpoint = Some(CacheBreakpoint::default());
            }
        }

        fn check_fit(
            &self,
            request: &CanonicalRequest,
            _capabilities: &Capabilities,
        ) -> Result<(), FitFailure> {
            if request.items.len() > self.max_items {
                return Err(FitFailure {
                    reason: "too many items".into(),
                });
            }
            Ok(())
        }
    }

    #[test]
    fn hooks_place_cache_marks_at_resume_points() {
        let (fixture, call, _) = open_scope();
        let prepared = fixture
            .prepare_with(&Hooks { max_items: 10 }, &scripted())
            .expect("prepare");
        let marks = prepared.input.cache_marks.expect("marks recorded");
        let marked: Vec<EntryId> = marks.iter().map(|entry| entry.entry_id).collect();
        assert_eq!(marked, [call]);
    }

    #[test]
    fn cache_placement_marks_the_resume_point_and_the_stable_tail() {
        let (fixture, call, _) = open_scope();
        let provider = ScriptedProvider::new(
            Script::new()
                .capabilities(Capabilities {
                    prompt_caching: true,
                    max_cache_breakpoints: Some(4),
                    ..Capabilities::default()
                })
                .turn(Turn::new().text("Done.")),
        );
        let hooks = CachePlacement::new();
        let prepared = fixture.prepare_with(&hooks, &provider).expect("prepare");
        let plan = hooks.into_plan().expect("a plan was placed");
        let marked: Vec<EntryId> = prepared
            .input
            .cache_marks
            .expect("marks recorded")
            .iter()
            .map(|entry| entry.entry_id)
            .collect();
        let planned: Vec<EntryId> = plan.cache_marks().iter().filter_map(entry_of).collect();
        assert!(marked.contains(&call), "the resume point is marked");
        let mut sorted = planned.clone();
        sorted.sort_by_key(|id| {
            prepared
                .request
                .items
                .iter()
                .position(|item| entry_of(&item.source) == Some(*id))
        });
        assert_eq!(marked, sorted);
        assert!(
            prepared.request.preamble.system[0]
                .cache_breakpoint
                .is_some()
        );
    }

    #[test]
    fn cache_placement_places_nothing_without_prompt_caching() {
        let (fixture, _, _) = open_scope();
        let provider = ScriptedProvider::new(
            Script::new()
                .capabilities(Capabilities::default())
                .turn(Turn::new().text("Done.")),
        );
        let prepared = fixture
            .prepare_with(&CachePlacement::new(), &provider)
            .expect("prepare");
        assert_eq!(prepared.input.cache_marks, Some(Vec::new()));
    }

    #[test]
    fn a_request_that_does_not_fit_is_a_preparation_failure() {
        let (fixture, _, _) = open_scope();
        let error = fixture
            .prepare_with(&Hooks { max_items: 2 }, &scripted())
            .expect_err("does not fit");
        assert!(matches!(error, PrepareError::Fit(_)));
    }

    #[test]
    fn a_different_preamble_is_refused() {
        let (mut fixture, _, _) = open_scope();
        fixture.preamble.0.system[0].text = "You are verbose.".into();
        let error = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect_err("preamble changed");
        assert!(matches!(error, PrepareError::PreambleMismatch { .. }));
    }

    #[test]
    fn an_unanswered_call_cannot_be_lowered() {
        let mut fixture = Fixture::new();
        fixture.add(&Item::text(Role::User, "Go."));
        fixture.add(&enter_call());
        let error = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect_err("call has no result");
        assert!(matches!(error, PrepareError::Lower(_)));
    }

    fn load_object(store: &MemoryObjectStore, object: &ObjectRef) -> Vec<u8> {
        store
            .get(&Digest::from_bytes(*object.digest()))
            .expect("stored object")
            .bytes
    }
}
