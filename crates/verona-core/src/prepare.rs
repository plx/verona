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
//!    item's [`RequestSourceRef`] is its entry's id ([`entry_source`]), so
//!    the adapter's source map leads back to entries.
//! 2. **Hooks.** [`PrepareHooks`] places cache breakpoints, given the resume
//!    points of the open attempts. After step 3 it checks that the request
//!    fits. A request that does not fit is a preparation failure (spec 13.2).
//!    [`CachePlacement`] places breakpoints with `verona_context::cache`, and
//!    [`ContextFit`] measures the path with `verona_model::pressure` and
//!    refuses a hard measurement. One [`ContextFit`] can wrap a
//!    [`CachePlacement`], so a single hooks value does both.
//! 3. **Lower.** The adapter's [`ProviderAdapter::lower`] produces the exact
//!    body, a source map, and the transformations it made. [`RequestCosts`]
//!    reads there which blocks the adapter left out, so they cost nothing.
//! 4. **Freeze.** [`prepare`] stores the body bytes, the source map, the
//!    model configuration, and the transformations as objects, and builds
//!    the [`InvocationInput`] that names them. Its `cache_marks` name the
//!    entries whose breakpoints the adapter sent: a breakpoint the adapter
//!    reports as [`Change::CacheBreakpointDropped`] is left out.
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
//! [`RequestSourceRef`]: verona_provider::request::RequestSourceRef
//! [`Provenance::Copy`]: verona_provider::request::Provenance::Copy

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use verona_catalog::family::ModelFamily;
use verona_catalog::model::{Catalog, Model as CatalogModel};
use verona_content::block::{ContentBlock, DocumentBlock, MediaSource};
use verona_content::item::Item;
use verona_context::accounting::ModelLimits;
use verona_context::cache::{CachePlan, CachePolicy, Placement};
use verona_context::tool_catalog::DeferredTools;
use verona_instructions::InstructionLoad;
use verona_model::apply::Payload;
use verona_model::capability::CapabilityError;
use verona_model::entry::{CapabilityAction, ContextEntry};
use verona_model::epoch::Epoch;
use verona_model::id::{
    AttemptId, EntryId, EpochId, InvocationId, NoteId, ObjectRef, OutcomeId, ProjectionId,
    RevisionId, Seq, SessionId,
};
use verona_model::invocation::InvocationInput;
use verona_model::pressure::{
    Measurement, PressureThresholds, PressureTier, ThresholdError, TokenCosts, measure,
};
use verona_model::refs::{EntryRef, EventRef, SourceRef};
use verona_model::state::SessionState;
use verona_model::tree::{Path, StackError};
use verona_permissions::provenance::Observations;
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::{
    Capabilities, Change, LoweredRequest, OmittedBlocks, ProviderAdapter,
};
use verona_provider::error::LowerError;
use verona_provider::request::{
    CanonicalRequest, OutputLimits, Preamble, PreambleSource, ReasoningControls, RequestItem,
    RequestSourceRef, SystemBlock, ToolChoice, ToolDefinition, ToolLoad, ToolSpec,
};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_tokens::estimator::TokenEstimator;
use verona_tokens::heuristic::{MESSAGE_OVERHEAD_TOKENS, REQUEST_OVERHEAD_TOKENS};
use verona_tools::{
    registry::{RegisteredTool, ToolOrigin, ToolRegistry},
    tool::ToolVariant,
};
use verona_tools_patch::selection::{EditPolicy, EditStyle};
use verona_types::{
    BaselineTokens, BindingNamespace, McpDescriptionId, MediaType, ModelId, ProviderId, ToolCallId,
};

use crate::api::ApiError;
use crate::scope_tools::{SCOPE_GUIDANCE_SOURCE, scope_guidance};

mod counts;
mod pdf;
pub(crate) mod sequence;
pub(crate) use counts::RequestCounter;
pub use sequence::MaterializedItem;

/// The request source reference for a context entry: the entry id's text
/// form.
#[must_use]
pub fn entry_source(id: EntryId) -> RequestSourceRef {
    RequestSourceRef::new(id.to_string())
}

/// The entry a request source reference names, if it names one. Preamble
/// sources name no entry. Repeated placements append an occurrence number.
#[must_use]
pub fn entry_of(source: &RequestSourceRef) -> Option<EntryId> {
    source.as_str().split('#').next()?.parse().ok()
}

/// The preamble of an epoch, in request form: system blocks, then tool
/// definitions in registry order (spec 4.3).
///
/// It is fixed for the life of an epoch. Its stored form, the JSON of the
/// base [`Preamble`] and its family alternatives, is the object named by
/// the epoch's `preamble_ref`. [`prepare`] verifies this reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPreamble {
    /// Ordered base system blocks and tool definitions.
    #[serde(flatten)]
    pub(crate) base: Preamble,
    /// Alternative presentations snapshotted under each qualified tool name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    variants: BTreeMap<String, BTreeMap<ModelFamily, ToolVariant>>,
    /// Named immutable manuals advertised at this epoch's start.
    #[serde(
        default,
        skip_serializing_if = "verona_model::capability::Index::is_empty"
    )]
    pub(crate) capability_index: verona_model::capability::Index,
    /// Edit tool selection available in this epoch. Earlier epochs keep their original tool list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) editing: Option<EditPolicy>,
    /// Optional host-authorized search routes bound to this epoch (#204).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) web_search: Option<verona_tools_web::search::Registration>,
    /// Recorded inventory and selection of installed skills. The provider receives
    /// only the corresponding metadata block in the base preamble.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) skill_catalog_ref: Option<ObjectRef>,
    /// Snapshotted outside the provider-visible base preamble (#246).
    #[serde(default, skip_serializing_if = "DeferredTools::is_empty")]
    deferred_tools: DeferredTools,
    // Keep inline MCP approval identities outside provider schemas. Deferred
    // tools already carry theirs. Earlier epochs retain their exact bytes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) mcp_descriptions: BTreeMap<String, McpDescriptionId>,
    // Earlier epochs must keep their exact tool-result prefixes for signed
    // provider content (§4.5). This affects display only, never permission.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) label_tool_results: bool,
    /// The load whose text a system block holds. It is not part of the stored
    /// preamble. A session that starts with this preamble records it as a
    /// snapshot of its own (#797).
    #[serde(skip)]
    pub(crate) instructions: Option<std::sync::Arc<InstructionLoad>>,
}

impl Default for RequestPreamble {
    fn default() -> Self {
        Preamble::default().into()
    }
}

impl From<Preamble> for RequestPreamble {
    fn from(base: Preamble) -> Self {
        Self {
            base,
            variants: BTreeMap::new(),
            capability_index: verona_model::capability::Index::default(),
            editing: None,
            web_search: None,
            skill_catalog_ref: None,
            deferred_tools: DeferredTools::default(),
            mcp_descriptions: BTreeMap::new(),
            label_tool_results: true,
            instructions: None,
        }
    }
}

impl RequestPreamble {
    /// The preamble for an assembled system prompt and a tool registry.
    ///
    /// System block `i` has the source [`PreambleSource::System`]`(i)`, and
    /// each tool [`PreambleSource::Tool`] with its name.
    #[must_use]
    pub fn assemble(prompt: &SystemPrompt, tools: &ToolRegistry) -> Self {
        Self::assemble_selected(prompt, tools, None)
    }

    /// Choose which registered definitions to defer before starting the epoch.
    /// The optional catalog gets one stable index line, independent of contents.
    /// Deferred names require a search and a live capability load before dispatch.
    #[must_use]
    pub fn assemble_with_deferred(
        prompt: &SystemPrompt,
        tools: &ToolRegistry,
        defer: impl Fn(&RegisteredTool) -> bool,
    ) -> Self {
        Self::assemble_selected(prompt, tools, Some(&defer))
    }

    fn assemble_selected(
        prompt: &SystemPrompt,
        tools: &ToolRegistry,
        defer: Option<&dyn Fn(&RegisteredTool) -> bool>,
    ) -> Self {
        let mut system: Vec<_> = prompt
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| {
                SystemBlock::new(PreambleSource::System(index), block.text.clone())
            })
            .collect();
        let mut variants = BTreeMap::new();
        let (definitions, deferred_tools) = if let Some(defer) = defer {
            system.push(SystemBlock::new(
                DeferredTools::INDEX_SOURCE,
                DeferredTools::INDEX,
            ));
            DeferredTools::select(tools, defer)
        } else {
            (tools.definitions(), DeferredTools::default())
        };
        let editing = ["edit", "apply_patch"]
            .iter()
            .all(|name| {
                definitions.iter().any(|tool| tool.name == *name)
                    && tools
                        .get(name)
                        .is_some_and(|t| t.origin() == &ToolOrigin::Builtin)
            })
            .then(EditPolicy::default);
        let mut mcp_descriptions = BTreeMap::new();
        let tools = definitions
            .into_iter()
            .map(|tool| {
                if let Some(id) = tool.mcp_description_id {
                    mcp_descriptions.insert(tool.name.clone(), id);
                }
                if !tool.variants.is_empty() {
                    variants.insert(tool.name.clone(), tool.variants);
                }
                let source = RequestSourceRef::preamble(PreambleSource::Tool(&tool.name));
                ToolDefinition::function(source, tool.name, tool.description, tool.input_schema)
            })
            .collect();
        Self {
            base: Preamble { system, tools },
            variants,
            capability_index: verona_model::capability::Index::default(),
            editing,
            web_search: None,
            skill_catalog_ref: None,
            deferred_tools,
            mcp_descriptions,
            label_tool_results: true,
            instructions: None,
        }
    }

    /// Adds the instruction files that a session starts with, as a system
    /// block. A session that starts with this preamble records the load, so
    /// that it loads none of these files again when a tool reaches them
    /// ([`SchedulerConfig::instructions`](crate::scheduler::SchedulerConfig::instructions)).
    pub fn set_instructions(&mut self, load: std::sync::Arc<InstructionLoad>) {
        if !load.snapshot.text.is_empty() {
            self.push_system(SystemBlock::new(
                PreambleSource::Block("project-instructions"),
                load.snapshot.text.clone(),
            ));
        }
        self.instructions = Some(load);
    }

    /// The editing interface that the epoch's policy selects for `model`.
    /// `None` when the epoch has no selection.
    pub(crate) fn edit_style(&self, model: &ModelId) -> Option<EditStyle> {
        Some(self.editing.as_ref()?.select(model.as_str()))
    }

    /// Lower only the presentations declared in this frozen epoch. A tool keeps
    /// its registered name, source identity and position for every family.
    fn for_model(
        &self,
        model: &ModelId,
        editing: Option<EditStyle>,
    ) -> (Preamble, BTreeMap<String, Option<ModelFamily>>) {
        let mut preamble = self.base.clone();
        if let Some(style) = editing {
            preamble.tools.retain(|t| style.offers(t.spec.name()));
        }
        let mut selected = BTreeMap::new();
        for tool in &mut preamble.tools {
            if let ToolSpec::Function {
                name,
                description,
                input_schema,
            } = &mut tool.spec
                && let Some(variants) = self.variants.get(name)
            {
                let variant = ToolVariant::select(variants, model.as_str());
                if let Some((_, variant)) = variant {
                    description.clone_from(&variant.description);
                    input_schema.clone_from(&variant.input_schema);
                }
                selected.insert(name.clone(), variant.map(|(key, _)| key.clone()));
            }
        }
        (preamble, selected)
    }

    /// Gives `built` the edit tools of `style` in place of those the policy
    /// selected for its model. Call it before any other change to the tools
    /// that [`build_request`] chose, because it chooses them again.
    pub(crate) fn offer_edit_tools(&self, built: &mut BuiltRequest, style: EditStyle) {
        let (preamble, variants) = self.for_model(&built.request.model, Some(style));
        built.request.preamble = preamble;
        built.tool_variants.retain(|name, _| style.offers(name));
        built.tool_variants.extend(variants);
        built.edit_style = Some(style);
    }

    /// Retains the base definitions and family-specific presentations of the allowed tools.
    pub(crate) fn retain_tools(&mut self, allows: impl Fn(&str) -> bool) {
        if !allows(verona_tools_web::search::WEB_SEARCH) {
            self.web_search = None;
        }
        self.base.tools.retain(|tool| allows(tool.spec.name()));
        self.variants.retain(|name, _| allows(name));
        self.mcp_descriptions.retain(|name, _| allows(name));
        self.deferred_tools.retain(allows);
        if !["edit", "apply_patch"]
            .iter()
            .all(|name| self.tool_names().any(|n| n == *name))
        {
            self.editing = None;
        }
    }

    /// Removes what the engine's own system blocks say about tools that the
    /// preamble does not declare (#1330).
    pub(crate) fn retain_guidance(&mut self) {
        let Preamble { system, tools } = &mut self.base;
        let declared = |name: &str| tools.iter().any(|tool| tool.spec.name() == name);
        system.retain_mut(|block| match block.source.as_preamble() {
            Some(DeferredTools::INDEX_SOURCE) => declared(ToolLoad::SEARCH),
            Some(SCOPE_GUIDANCE_SOURCE) => {
                block.text = scope_guidance(declared);
                !block.text.is_empty()
            }
            _ => true,
        });
    }

    // Editor sources arrive after the host assembled its preamble. Preserve
    // its selection and keep the joint inventory in registry order (#232).
    pub(crate) fn defer_client_tools(&mut self, tools: &ToolRegistry, mut names: BTreeSet<String>) {
        // Crossing the inline limit must not change the system prefix.
        if !self
            .base
            .system
            .iter()
            .any(|block| block.source.as_preamble() == Some(DeferredTools::INDEX_SOURCE))
        {
            self.base.system.push(SystemBlock::new(
                DeferredTools::INDEX_SOURCE,
                DeferredTools::INDEX,
            ));
        }
        if names.is_empty() {
            return;
        }
        names.extend(
            self.deferred_tools
                .definitions()
                .iter()
                .map(|tool| tool.name.clone()),
        );
        (_, self.deferred_tools) = DeferredTools::select(tools, |tool| names.contains(tool.name()));
    }

    /// Definitions available for later loading, including their variants.
    #[must_use]
    pub const fn deferred_tools(&self) -> &DeferredTools {
        &self.deferred_tools
    }

    pub(crate) fn mcp_description_id(&self, name: &str) -> Option<McpDescriptionId> {
        self.mcp_descriptions
            .get(name)
            .copied()
            .or_else(|| self.deferred_tools.get(name)?.mcp_description_id)
    }

    /// The bytes the preamble is stored as.
    ///
    /// # Errors
    ///
    /// When the preamble cannot be encoded.
    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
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
        self.base.tools.iter().map(|tool| tool.spec.name())
    }

    /// Ordered base system blocks and tool definitions.
    #[must_use]
    pub fn base(&self) -> &Preamble {
        &self.base
    }

    /// Appends a block to the end of the base system prompt.
    pub fn push_system(&mut self, block: SystemBlock) {
        self.base.system.push(block);
    }

    /// Edit tool selection available in this epoch. Earlier epochs keep
    /// their original tool list.
    #[must_use]
    pub fn editing(&self) -> Option<&EditPolicy> {
        self.editing.as_ref()
    }

    /// Sets the edit tool selection for this epoch.
    pub fn set_editing(&mut self, editing: Option<EditPolicy>) {
        self.editing = editing;
    }

    /// Optional host-authorized search routes bound to this epoch (#204).
    #[must_use]
    pub fn web_search(&self) -> Option<&verona_tools_web::search::Registration> {
        self.web_search.as_ref()
    }

    /// Binds host-authorized search routes to this epoch, or removes them.
    pub fn set_web_search(&mut self, web_search: Option<verona_tools_web::search::Registration>) {
        self.web_search = web_search;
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
    /// The final response schema requested from a capable provider (#259).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Provider-specific fields keyed by the namespace the adapter reads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<BindingNamespace, Map<String, Value>>,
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
            output_schema: None,
            extras: BTreeMap::new(),
        }
    }

    pub(crate) fn apply_to(&self, request: &mut CanonicalRequest) {
        request.model = self.model.clone();
        request.reasoning = self.reasoning;
        request.output = self.output.clone();
        request.tool_choice = self.tool_choice.clone();
        request.parallel_tool_calls = self.parallel_tool_calls;
        request.output_schema.clone_from(&self.output_schema);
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
    /// Family used for each tool with registered alternatives. A null value
    /// records that the default definition was sent for this model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_variants: BTreeMap<String, Option<ModelFamily>>,
    /// Which editing interface this invocation received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_style: Option<EditStyle>,
    /// The recorded role resolution for an engine invocation (#109).
    /// Older frozen inputs and standalone preparation have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_resolution_ref: Option<ObjectRef>,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultLowering {
    /// The model entered the scope through a tool call, and the projection
    /// is the result for that call.
    AnswersCall {
        /// The entering call's id.
        call_id: ToolCallId,
        /// The expanded projection.
        content: Vec<ContentBlock>,
        /// Whether the result reports a failure.
        is_error: bool,
    },
    /// The scope has no call to answer (the harness or the user opened it,
    /// or it was proposed through inline markup), so policy chose this item.
    Placed(Item),
    /// Native trace items (including the entering answer or visible seam)
    /// and a cached alternative for a placement that cannot retain the calls.
    Trace {
        /// The trace with its archived source identities and copy provenance.
        native: Vec<MaterializedItem>,
        /// The cached rendering, including any facts and visible elision.
        cached: Option<Vec<MaterializedItem>>,
    },
}

/// Why an entry could not be materialized.
///
/// A scope tool's refusal shows this error with its causes to the model, and
/// the journal stores the refusal. So a changed message, or a message on a
/// transparent variant, changes what both get. Write the error as text with
/// [`ErrorChain`](verona_types::error::ErrorChain), because `Display` leaves
/// out the causes.
#[derive(Debug, thiserror::Error)]
pub enum MaterializeError {
    /// An object could not be read.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// An object is not the JSON of an item or a capability.
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
    /// A capability's manual is invalid.
    #[error(transparent)]
    Capability(#[from] CapabilityError),
    /// The scope markers on the path of a covered attempt derive no stack.
    #[error(transparent)]
    Stack(#[from] StackError),
    /// An archived entry that a trace selects could not be materialized.
    #[error("trace entry {entry}")]
    TraceEntry {
        /// The archived entry.
        entry: EntryId,
        /// Why.
        source: Box<MaterializeError>,
    },
    /// A note that a trace states as a fact could not be read.
    #[error("trace note {note}")]
    TraceNote {
        /// The note.
        note: NoteId,
        /// Why.
        source: Box<ApiError>,
    },
    /// The materializer has no session state to find the result in.
    #[error("scope results require session state")]
    NoState,
    /// No closure of the attempt has the outcome that the entry names.
    #[error("missing matching closure for {0}")]
    MissingClosure(AttemptId),
    /// The session has no such outcome.
    #[error("missing outcome {0}")]
    MissingOutcome(OutcomeId),
    /// The outcome is not the one that the entry names, or it is another
    /// attempt's.
    #[error("scope result belongs to a different outcome or attempt")]
    ForeignOutcome,
    /// The outcome does not have the selected projection.
    #[error("outcome {outcome} has no projection {projection}")]
    MissingProjection {
        /// The outcome.
        outcome: OutcomeId,
        /// The projection that the entry selects.
        projection: ProjectionId,
    },
    /// The projection selects entries, states facts or leaves something out,
    /// and has no rendering that shows it.
    #[error("projection {0} requires a trace rendering")]
    NoRendering(ProjectionId),
    /// The projection's rendering has a role or a block that a result cannot
    /// have.
    #[error("projection {0} must render user text, images or documents")]
    UnsupportedRendering(ProjectionId),
    /// The session has no such attempt.
    #[error("missing attempt {0}")]
    MissingAttempt(AttemptId),
    /// No entry tree has the attempt's opening marker.
    #[error("missing opening tree for {0}")]
    MissingOpeningTree(AttemptId),
    /// The attempt's opening marker is not in its entry tree.
    #[error("missing opening marker for {0}")]
    MissingOpeningMarker(AttemptId),
    /// The revision that started the attempt is missing.
    #[error("missing opening revision for {0}")]
    MissingOpeningRevision(AttemptId),
    /// The path before an opening marker is broken.
    #[error("missing opening prefix")]
    MissingOpeningPrefix,
    /// A tool call opened the attempt, and no acknowledgment follows its
    /// marker.
    #[error("missing opening acknowledgment for {0}")]
    MissingAcknowledgment(AttemptId),
    /// The attempt's opening acknowledgment answers a call that is not in its
    /// protocol group.
    #[error("opening acknowledgment for {0} answers an unknown call")]
    UnknownCall(AttemptId),
    /// The entry tree that a trace selects from is missing.
    #[error("missing archive tree")]
    MissingArchiveTree,
    /// The session does not have a note that a trace states as a fact.
    #[error("missing trace note {0}")]
    MissingTraceNote(NoteId),
    /// The attempt is missing, or the path that it covers does not open it.
    #[error("missing covered attempt {0}")]
    MissingCoveredAttempt(AttemptId),
    /// The attempt has no closure, or no revision comes before it.
    #[error("missing covered revision for {0}")]
    MissingCoveredRevision(AttemptId),
    /// The path that the attempt covers is missing or is in another tree.
    #[error("missing covered path for {0}")]
    MissingCoveredPath(AttemptId),
    /// The attempt's region does not start on the path that it covers.
    #[error("missing covered region for {0}")]
    MissingCoveredRegion(AttemptId),
    /// A trace selects an entry of another region or session, or repeats an
    /// entry or takes one out of order.
    #[error("entry {entry} is outside the ordered trace region for {attempt}")]
    OutsideTrace {
        /// The selected entry.
        entry: EntryId,
        /// The attempt that the trace stands for.
        attempt: AttemptId,
    },
    /// A selected entry is not in the tree that the trace selects from.
    #[error("entry {0} is not in the entry tree")]
    MissingEntry(EntryId),
    /// A trace's cached rendering has a role or a block that a result cannot
    /// have.
    #[error("cached trace must contain user text, images or documents")]
    UnsupportedCachedTrace,
    /// The provider would refuse the selected calls, and the trace has no
    /// cached rendering to show instead.
    #[error("selected trace has an incomplete tool round and no cached rendering")]
    IncompleteTrace,
    /// An earlier item has the id of a selected call, and the trace has no
    /// cached rendering to show instead.
    #[error("selected trace repeats an earlier tool call id and has no cached rendering")]
    RepeatedCall,
    /// Another implementation of [`Materialize`] failed for a reason of its
    /// own.
    #[error(transparent)]
    Host(Box<dyn std::error::Error + Send + Sync>),
}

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

    /// A capability and its optional provider-native representation (spec 11.1).
    /// Ordinary manual-only materializers need not implement this method.
    ///
    /// # Errors
    /// When the capability cannot be read.
    fn capability_item(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        reference: &ObjectRef,
    ) -> Result<Option<RequestItem>, MaterializeError> {
        Ok(self
            .capability(entry, action, reference)?
            .map(|item| RequestItem::new(entry_source(entry.id()), item)))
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
    let object = store.get(content_ref.as_digest())?;
    Ok(serde_json::from_slice(&object.bytes)?)
}

/// The request fails the fit check (spec 13.2, section 10).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct FitFailure {
    /// Why the request does not fit.
    pub reason: String,
    /// The measurement that failed, when the check measured the path. Its
    /// tier is [`PressureTier::Hard`].
    pub measurement: Option<Measurement>,
}

impl FitFailure {
    /// A failure with a reason and no measurement.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            measurement: None,
        }
    }
}

/// Hooks run on the built request, before and after it is lowered.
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

    /// Checks that `request`, built from `path`, fits the model.
    ///
    /// Runs once the adapter has lowered `request`, and before anything is
    /// stored. `lowered` is what would be stored. It says what the adapter
    /// left out ([`LoweredRequest::omitted_blocks`]) and what preparation
    /// converted.
    ///
    /// # Errors
    ///
    /// When it does not fit. Preparation then fails and nothing is stored.
    fn check_fit(
        &self,
        path: &Path,
        request: &CanonicalRequest,
        lowered: &LoweredRequest,
        capabilities: &Capabilities,
    ) -> Result<(), FitFailure> {
        let _ = (path, request, lowered, capabilities);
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
    ttl: verona_provider::request::CacheTtl,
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

    /// Use this lifetime at all planned breakpoints.
    #[must_use]
    pub fn with_ttl(mut self, ttl: verona_provider::request::CacheTtl) -> Self {
        self.ttl = ttl;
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
        let boundaries: Vec<RequestSourceRef> = resume_points
            .iter()
            .filter_map(|&index| request.items.get(index))
            .map(|item| item.source.clone())
            .collect();
        let policy = CachePolicy::from_capabilities(capabilities).with_ttl(self.ttl);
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

/// What text counting cannot see, such as an image, a binary document, or a
/// file reference, is charged this many tokens. It is an allowance about the
/// size of one large image; a long PDF can cost more.
pub const MEDIA_TOKENS: BaselineTokens = BaselineTokens::new(1_600);

/// The share of the budget, in percent, at which [`ContextFit`] starts the
/// soft tier unless told otherwise.
pub const DEFAULT_SOFT_PERCENT: u8 = 80;

/// The token costs of the entries of one built request, counted with a
/// [`TokenEstimator`]: the [`TokenCosts`] that [`ContextFit`] measures with.
/// Every cost is a baseline count.
///
/// Each item is charged to the entry its source names ([`entry_of`]), plus
/// [`MESSAGE_OVERHEAD_TOKENS`] for its role and message framing. A note that a
/// trace states names no entry and follows the trace's own last item, so an
/// item without an entry is charged to the entry before it. The preamble,
/// [`REQUEST_OVERHEAD_TOKENS`] for the request's own framing, and any item that
/// has no entry before it either are fixed tokens. Text is counted as the
/// model reads it: block text, tool names, and the JSON of tool arguments and
/// schemas. What text counting cannot see costs [`MEDIA_TOKENS`].
///
/// A block that the adapter left out costs nothing. The [`OmittedBlocks`] of
/// the lowered request say which blocks those are, such as another provider's
/// search results or bound blocks on a copy. A block that the adapter sent
/// without some part of it counts in full, so the estimate errs high.
///
/// It counts the built request rather than the stored content objects, so
/// scope results and capabilities are charged as they are materialized.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestCosts {
    entries: BTreeMap<EntryId, BaselineTokens>,
    /// Items that are charged to no entry.
    other: BaselineTokens,
    /// The preamble and the request's own framing.
    preamble: BaselineTokens,
}

impl RequestCosts {
    /// Total baseline input across the preamble, tools, framing and all
    /// entries. Compare it with a billed budget only after
    /// `InputEstimate::at_baseline`.
    #[must_use]
    pub fn total_tokens(&self) -> BaselineTokens {
        self.entries
            .values()
            .copied()
            .fold(self.fixed(), BaselineTokens::saturating_add)
    }

    /// The part of the total that an earlier request with the same preamble
    /// held too: the preamble, the framing and the entries that `held` accepts.
    /// An item that is charged to no entry counts as new.
    pub(crate) fn kept_tokens(&self, mut held: impl FnMut(EntryId) -> bool) -> BaselineTokens {
        self.entries
            .iter()
            .filter(|(entry, _)| held(**entry))
            .map(|(_, tokens)| *tokens)
            .fold(self.preamble, BaselineTokens::saturating_add)
    }

    fn fixed(&self) -> BaselineTokens {
        self.preamble.saturating_add(self.other)
    }

    /// Estimates one materialized item's baseline token cost including
    /// message framing, with every block it holds. For an item of a request
    /// that an adapter lowered, use [`Self::sent_tokens`].
    #[must_use]
    pub fn item_tokens(item: &Item, estimator: &dyn TokenEstimator) -> BaselineTokens {
        message_tokens(&item.content, estimator)
    }

    /// Estimates what one item of a lowered request costs: its message framing
    /// and the blocks that are not in `omitted`. An item that has no block
    /// left sends no message, so it costs nothing. Shared by preparation and
    /// the offline context inspector.
    #[must_use]
    pub fn sent_tokens(
        item: &RequestItem,
        omitted: &OmittedBlocks,
        estimator: &dyn TokenEstimator,
    ) -> BaselineTokens {
        let content = item.item.content.iter();
        let sent: Vec<_> = content
            .enumerate()
            .filter(|(position, _)| !omitted.contains(&item.source, *position))
            .map(|(_, block)| block)
            .collect();
        if sent.is_empty() {
            return BaselineTokens::ZERO;
        }
        message_tokens(sent, estimator)
    }

    /// Counts `request` with `estimator`, without the blocks in `omitted`,
    /// which an adapter reports when it lowers the request
    /// ([`LoweredRequest::omitted_blocks`]).
    #[must_use]
    pub fn count(
        request: &CanonicalRequest,
        omitted: &OmittedBlocks,
        estimator: &dyn TokenEstimator,
    ) -> Self {
        let text = |text: &str| estimator.count_text(text).tokens;
        let json = |value: &Value| text(&value.to_string());
        let mut preamble = request
            .preamble
            .system
            .iter()
            .map(|block| text(&block.text))
            .fold(
                BaselineTokens::new(REQUEST_OVERHEAD_TOKENS),
                BaselineTokens::saturating_add,
            );
        for tool in &request.preamble.tools {
            let tokens = match &tool.spec {
                ToolSpec::Function {
                    name,
                    description,
                    input_schema,
                } => text(name)
                    .saturating_add(text(description))
                    .saturating_add(json(input_schema)),
                ToolSpec::Native { definition, .. } => json(definition),
            };
            preamble = preamble.saturating_add(tokens);
        }
        let mut other = BaselineTokens::ZERO;
        let mut entries: BTreeMap<EntryId, BaselineTokens> = BTreeMap::new();
        let mut charged = None;
        for item in &request.items {
            let tokens = Self::sent_tokens(item, omitted, estimator);
            charged = entry_of(&item.source).or(charged);
            match charged {
                Some(entry) => {
                    let total = entries.entry(entry).or_default();
                    *total = total.saturating_add(tokens);
                }
                None => other = other.saturating_add(tokens),
            }
        }
        Self {
            entries,
            other,
            preamble,
        }
    }
}

/// Hands the costs to [`verona_model::pressure`], whose thresholds are in
/// billed tokens. Each baseline count is taken as billed without
/// calibration ([`BaselineTokens::as_uncalibrated_billed`]), so a
/// measurement made with these costs is not calibrated.
impl TokenCosts for RequestCosts {
    fn entry_tokens(&self, entry: &ContextEntry) -> u64 {
        self.entries
            .get(&entry.id())
            .copied()
            .unwrap_or(BaselineTokens::ZERO)
            .as_uncalibrated_billed()
            .get()
    }

    fn fixed_tokens(&self) -> u64 {
        self.fixed().as_uncalibrated_billed().get()
    }
}

fn message_tokens<'a>(
    content: impl IntoIterator<Item = &'a ContentBlock>,
    estimator: &dyn TokenEstimator,
) -> BaselineTokens {
    content
        .into_iter()
        .map(|block| block_tokens(block, estimator))
        .fold(
            BaselineTokens::new(MESSAGE_OVERHEAD_TOKENS),
            BaselineTokens::saturating_add,
        )
}

fn block_tokens(block: &ContentBlock, estimator: &dyn TokenEstimator) -> BaselineTokens {
    let text = |text: &str| estimator.count_text(text).tokens;
    let json = |value: &Value| text(&value.to_string());
    match block {
        ContentBlock::Text(block) => text(&block.text),
        ContentBlock::Reasoning(block) => block
            .summary
            .iter()
            .map(|summary| text(summary))
            .fold(text(&block.text), BaselineTokens::saturating_add),
        ContentBlock::ToolCall(call) => text(&call.name).saturating_add(json(&call.arguments)),
        ContentBlock::ToolResult(result) => result
            .content
            .iter()
            .map(|block| block_tokens(block, estimator))
            .sum(),
        ContentBlock::Image(_) => MEDIA_TOKENS,
        ContentBlock::Document(document) => document_tokens(document, estimator),
        ContentBlock::ServerToolCall(call) => text(&call.name).saturating_add(json(&call.input)),
        ContentBlock::ServerToolResult(result) => json(&result.content),
        ContentBlock::Opaque(block) => json(&block.raw),
    }
}

fn document_tokens(document: &DocumentBlock, estimator: &dyn TokenEstimator) -> BaselineTokens {
    let text = |text: &str| estimator.count_text(text).tokens;
    let body = match &document.source {
        MediaSource::Text { text: body, .. } => text(body),
        MediaSource::Base64 { .. } | MediaSource::Url { .. } | MediaSource::File { .. } => {
            MEDIA_TOKENS
        }
    };
    [document.title.as_deref(), document.context.as_deref()]
        .into_iter()
        .flatten()
        .map(text)
        .fold(body, BaselineTokens::saturating_add)
}

/// The pressure thresholds for a request to `model` from the model catalog
/// (spec 10.1), through [`ModelLimits::thresholds`].
///
/// The output reserved is what the request may produce:
/// `output.max_output_tokens`, or the model's output limit when the request
/// sets none. The soft tier starts at `soft_percent` of the budget, capped
/// at 100.
///
/// # Errors
///
/// None in practice: the soft threshold is never above the budget. The
/// result is a `Result` because [`PressureThresholds::new`] is.
pub fn fit_thresholds(
    model: &CatalogModel,
    output: &OutputLimits,
    soft_percent: u8,
) -> Result<PressureThresholds, ThresholdError> {
    let reserve = output.max_output_tokens.unwrap_or(model.output_limit);
    ModelLimits::of(model).thresholds(reserve, soft_percent)
}

/// Where [`ContextFit`] takes its thresholds from.
#[derive(Debug, Clone)]
enum ThresholdSource<'a> {
    Fixed(PressureThresholds),
    Catalog {
        catalog: &'a Catalog,
        provider: ProviderId,
        soft_percent: u8,
    },
}

/// Hooks that check the request fits with [`verona_model::pressure`] (#98).
///
/// The check measures the live path with [`RequestCosts`], counted by a
/// [`TokenEstimator`], against [`PressureThresholds`] that are either given
/// or derived from the model catalog with [`fit_thresholds`]. Its
/// measurement is not calibrated: the baseline costs are taken as billed
/// tokens ([`BaselineTokens::as_uncalibrated_billed`]), with no observed
/// overhead. The agent loop measures a calibrated `InputEstimate` instead. A
/// [`PressureTier::Hard`] measurement fails preparation with a
/// [`FitFailure`] that carries it, so nothing is stored or sent (spec 10.1,
/// 13.2). A soft measurement prepares; acting on it is the caller's.
///
/// Thresholds come from the catalog entry for the request's model under the
/// configured provider. A model the catalog does not list has no known
/// window, so the check passes and records no measurement.
///
/// Repeated checks reuse token counts by text digest and tokenizer family.
/// The cache is bounded and belongs to this checker. Each check still
/// measures the current request and applies the current model's budget.
///
/// Cache placement is delegated to the wrapped hooks: wrap a
/// [`CachePlacement`] with [`ContextFit::with_placement`] so one hooks value
/// does both. The wrapped hooks' own fit check runs after this one.
#[derive(Debug)]
pub struct ContextFit<'a, H = NoHooks> {
    estimator: &'a dyn TokenEstimator,
    counts: RequestCounter,
    thresholds: ThresholdSource<'a>,
    inner: H,
    measurement: RefCell<Option<Measurement>>,
}

impl<'a> ContextFit<'a> {
    /// A fit check with fixed thresholds.
    #[must_use]
    pub fn new(estimator: &'a dyn TokenEstimator, thresholds: PressureThresholds) -> Self {
        Self {
            estimator,
            counts: RequestCounter::default(),
            thresholds: ThresholdSource::Fixed(thresholds),
            inner: NoHooks,
            measurement: RefCell::new(None),
        }
    }

    /// A fit check whose thresholds come from `catalog`'s entry for the
    /// request's model under `provider`, with the soft tier at
    /// [`DEFAULT_SOFT_PERCENT`] of the budget.
    #[must_use]
    pub fn from_catalog(
        estimator: &'a dyn TokenEstimator,
        catalog: &'a Catalog,
        provider: impl Into<ProviderId>,
    ) -> Self {
        Self {
            estimator,
            counts: RequestCounter::default(),
            thresholds: ThresholdSource::Catalog {
                catalog,
                provider: provider.into(),
                soft_percent: DEFAULT_SOFT_PERCENT,
            },
            inner: NoHooks,
            measurement: RefCell::new(None),
        }
    }
}

impl<'a, H> ContextFit<'a, H> {
    /// Wraps `inner`, which places cache breakpoints and may add its own
    /// fit check.
    #[must_use]
    pub fn with_placement<I: PrepareHooks>(self, inner: I) -> ContextFit<'a, I> {
        ContextFit {
            estimator: self.estimator,
            counts: self.counts,
            thresholds: self.thresholds,
            inner,
            measurement: self.measurement,
        }
    }

    /// The last measurement, once preparation has run the check: what
    /// `context.pressure_measured` records. `None` when the model's
    /// thresholds were unknown.
    #[must_use]
    pub fn measurement(&self) -> Option<Measurement> {
        *self.measurement.borrow()
    }

    /// The wrapped hooks, such as a [`CachePlacement`] whose plan the next
    /// turn needs.
    #[must_use]
    pub fn into_inner(self) -> H {
        self.inner
    }

    fn thresholds(&self, request: &CanonicalRequest) -> Option<PressureThresholds> {
        match &self.thresholds {
            ThresholdSource::Fixed(thresholds) => Some(*thresholds),
            ThresholdSource::Catalog {
                catalog,
                provider,
                soft_percent,
            } => catalog
                .get(provider, &request.model)
                .and_then(|model| fit_thresholds(model, &request.output, *soft_percent).ok()),
        }
    }
}

impl<H: PrepareHooks> PrepareHooks for ContextFit<'_, H> {
    fn place_cache_breakpoints(
        &self,
        request: &mut CanonicalRequest,
        resume_points: &[usize],
        capabilities: &Capabilities,
    ) {
        self.inner
            .place_cache_breakpoints(request, resume_points, capabilities);
    }

    fn check_fit(
        &self,
        path: &Path,
        request: &CanonicalRequest,
        lowered: &LoweredRequest,
        capabilities: &Capabilities,
    ) -> Result<(), FitFailure> {
        let measured = self.thresholds(request).map(|thresholds| {
            let omitted = lowered.omitted_blocks();
            let mut costs = self.counts.measure(request, &omitted, self.estimator);
            // Archived trace sources can be outside the live path. Their
            // bytes are still in the request and must count against its budget.
            let live: BTreeSet<_> = path.iter_rev().map(ContextEntry::id).collect();
            costs.entries.retain(|source, tokens| {
                if live.contains(source) {
                    true
                } else {
                    costs.other = costs.other.saturating_add(*tokens);
                    false
                }
            });
            measure(path, &costs, thresholds)
        });
        *self.measurement.borrow_mut() = measured;
        if let Some(measured) = measured
            && measured.tier == PressureTier::Hard
        {
            return Err(FitFailure {
                reason: format!(
                    "an estimated {} tokens is over the budget of {} for {}",
                    measured.estimated_tokens, measured.budget_tokens, request.model
                ),
                measurement: Some(measured),
            });
        }
        self.inner.check_fit(path, request, lowered, capabilities)
    }
}

/// Why an invocation could not be prepared. Nothing was sent.
#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    /// The path belongs to another epoch.
    #[error("the path is in epoch {path}, not {epoch}")]
    ForeignPath {
        /// The path's epoch.
        path: EpochId,
        /// The epoch being prepared for.
        epoch: EpochId,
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
    #[error("the path's attempt stack is invalid")]
    Stack(#[from] StackError),
    /// An entry could not be materialized.
    #[error("entry {entry} could not be materialized")]
    Materialize {
        /// The entry.
        entry: EntryId,
        /// Why.
        #[source]
        error: MaterializeError,
    },
    /// The request does not fit.
    #[error("the request does not fit")]
    Fit(#[from] FitFailure),
    /// The adapter could not produce a valid request.
    #[error("the adapter could not lower the request")]
    Lower(#[from] LowerError),
    /// A frozen object could not be encoded.
    #[error("could not encode a frozen object")]
    Encode(#[source] serde_json::Error),
    /// The object store failed.
    #[error("could not store a frozen object")]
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

// Selection and lowering need no invocation identity, writer or journal
// mutation. The same inputs can render a read-only preview (#623).
pub(crate) struct RequestView<'a> {
    pub(crate) session_id: SessionId,
    pub(crate) epoch: &'a Epoch,
    pub(crate) preamble: &'a RequestPreamble,
    pub(crate) path: &'a Path,
    pub(crate) config: &'a ModelConfig,
}

impl<'a> From<&PrepareInput<'a>> for RequestView<'a> {
    fn from(input: &PrepareInput<'a>) -> Self {
        Self {
            session_id: input.session_id,
            epoch: input.epoch,
            preamble: input.preamble,
            path: input.path,
            config: input.config,
        }
    }
}

impl RequestView<'_> {
    fn standalone(
        &self,
        materializer: &dyn Materialize,
        adapter: &dyn ProviderAdapter,
    ) -> Result<BuiltRequest, PrepareError> {
        let mut built = select(self, materializer)?;
        if let Some(search) = self.preamble.web_search {
            // Standalone preparation has no live delegation policy.
            search.select(&mut built.request, &adapter.info().id, false);
        }
        Ok(built)
    }

    pub(crate) fn preview(
        &self,
        materializer: &dyn Materialize,
        adapter: &dyn ProviderAdapter,
    ) -> Result<LoweredRequest, PrepareError> {
        let mut built = self.standalone(materializer, adapter)?;
        self.lower(&mut built, &CachePlacement::new(), adapter)
    }

    fn lower(
        &self,
        built: &mut BuiltRequest,
        hooks: &dyn PrepareHooks,
        adapter: &dyn ProviderAdapter,
    ) -> Result<LoweredRequest, PrepareError> {
        let preamble_ref = self.preamble.object_ref().map_err(PrepareError::Encode)?;
        if preamble_ref != self.epoch.preamble_ref {
            return Err(PrepareError::PreambleMismatch {
                expected: self.epoch.preamble_ref,
                actual: preamble_ref,
            });
        }
        let request = &mut built.request;
        let capabilities = adapter.capabilities(&request.model);
        let mut conversions =
            pdf::fit_tool_media(request, &capabilities, adapter.uses_inline_media_types());
        if self.preamble.label_tool_results {
            report_notices(request, &mut conversions);
        }
        hooks.place_cache_breakpoints(request, &built.resume_points, &capabilities);
        let mut lowered = adapter.lower(request)?;
        lowered.source_map.record_tool_loads(request);
        lowered.transformations.splice(..0, conversions);
        hooks.check_fit(self.path, request, &lowered, &capabilities)?;
        Ok(lowered)
    }
}

/// The blocks that `adapter` leaves out of `request`, for an estimate that is
/// made before the request is prepared. It first converts the tool media in
/// `request` as preparation does, because the adapter can refuse them as they
/// are.
pub(crate) fn omitted_blocks(
    request: &mut CanonicalRequest,
    adapter: &dyn ProviderAdapter,
) -> Result<OmittedBlocks, LowerError> {
    let capabilities = adapter.capabilities(&request.model);
    pdf::fit_tool_media(request, &capabilities, adapter.uses_inline_media_types());
    Ok(adapter.lower(request)?.omitted_blocks())
}

/// A built request and what preparing it needs to know about the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltRequest {
    /// The canonical request.
    pub request: CanonicalRequest,
    /// The variant selected for each tool with family-specific definitions.
    pub tool_variants: BTreeMap<String, Option<ModelFamily>>,
    /// The editing interface of this invocation. `None` when the epoch has
    /// no selection.
    pub edit_style: Option<EditStyle>,
    /// The entries that produced items, in order, one per item.
    pub item_entries: Vec<EntryId>,
    /// The sources of the included content, in order, without repeats.
    ///
    /// A request of the session's own conversation starts with a context
    /// entry. A request that the harness makes for itself starts with what it
    /// is for, such as its instruction. [`last_conversation_input`] tells the
    /// two apart by this.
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
    select(&RequestView::from(input), materializer)
}

fn select(
    input: &RequestView<'_>,
    materializer: &dyn Materialize,
) -> Result<BuiltRequest, PrepareError> {
    select_with_positions(input, materializer).map(|(built, _)| built)
}

// The cache cost of a cut (#654) needs the same live positions as the
// resume points. Individual request items can name archived trace entries.
pub(crate) fn select_with_positions(
    input: &RequestView<'_>,
    materializer: &dyn Materialize,
) -> Result<(BuiltRequest, BTreeMap<EntryId, usize>), PrepareError> {
    let epoch_id = input.epoch.id;
    if input.path.epoch_id() != epoch_id {
        return Err(PrepareError::ForeignPath {
            path: input.path.epoch_id(),
            epoch: epoch_id,
        });
    }
    let stack = input.path.stack()?;

    let mut request = CanonicalRequest::new(input.config.model.clone());
    let edit_style = input.preamble.edit_style(&input.config.model);
    let (preamble, mut tool_variants) = input.preamble.for_model(&input.config.model, edit_style);
    request.preamble = preamble;
    input.config.apply_to(&mut request);

    let mut item_entries = Vec::new();
    let mut included = Included::default();
    // How many items the path had produced after each entry.
    let mut items_through: BTreeMap<EntryId, usize> = BTreeMap::new();

    let entries = input.path.entries();
    let items = sequence::materialize(&entries, epoch_id, materializer)
        .map_err(|(entry, error)| PrepareError::Materialize { entry, error })?;
    for (entry, items) in entries.into_iter().zip(items) {
        for mut item in items {
            if let Some(load) = &mut item.request.tool_load
                && let Some(tool) = input.preamble.deferred_tools.get(&load.name)
                && !tool.variants.is_empty()
            {
                let selected = ToolVariant::select(&tool.variants, input.config.model.as_str());
                if let Some((_, variant)) = selected {
                    load.description.clone_from(&variant.description);
                    load.input_schema.clone_from(&variant.input_schema);
                    item.request.item = load.manual();
                }
                tool_variants.insert(
                    load.name.clone(),
                    selected.map(|(family, _)| family.clone()),
                );
            }
            included.push(SourceRef::Entry {
                entry: EntryRef {
                    session_id: input.session_id,
                    entry_id: entry.id(),
                },
            });
            for source in item.sources {
                included.push(source);
            }
            item_entries.push(entry_of(&item.request.source).unwrap_or(entry.id()));
            // Annotate only the final selected copy, including nested and
            // copied traces, without multiplying labels during expansion.
            let mut selected = item.request;
            if input.preamble.label_tool_results {
                verona_permissions::provenance::mark_tool_results(&mut selected.item);
            }
            request.items.push(selected);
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

    let built = BuiltRequest {
        request,
        tool_variants,
        edit_style,
        item_entries,
        included_source_refs: included.refs,
        resume_points,
    };
    Ok((built, items_through))
}

/// The input of the last request of the session's own conversation that a model
/// received in `epoch`.
///
/// The harness also makes requests for itself: the summary of a fetched page
/// and the handoff of a compaction. They are recorded in the same epoch, but
/// they can run on another model and hold only a part of the context. They do
/// not count here (#1395).
#[must_use]
pub fn last_conversation_input(state: &SessionState, epoch: EpochId) -> Option<&InvocationInput> {
    let received = state.invocations.records().filter(|r| r.model_received());
    received
        .map(|record| &record.input)
        .filter(|input| input.epoch_id == epoch && is_conversation(input))
        .max_by_key(|input| input.observed_through_seq)
}

/// Whether the request carries the session's own conversation. Its role does
/// not tell, because a user can select any role for the conversation.
fn is_conversation(input: &InvocationInput) -> bool {
    // An input without sources names no other purpose.
    let first = input.included_source_refs.first();
    first.is_none_or(|source| matches!(source, SourceRef::Entry { .. }))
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedInvocation {
    /// The frozen input, as the `invocation.prepared` event records it.
    pub input: InvocationInput,
    /// The canonical request that was lowered.
    pub request: CanonicalRequest,
    /// The lowered request. Its body is the object `input.request_ref`
    /// names. Pass it to the adapter's `stream` to dispatch.
    pub lowered: LoweredRequest,
}

/// Follow only the selection's declared sources. For a canonical request the
/// caller has already classified the visible blocks. Excerpts pass `None`:
/// inspect the original objects for them and for summary ancestors, where
/// provider-run tool results share an invocation reference with plain text.
pub(crate) fn selected_observations(
    session: &crate::session::Session,
    sources: &[SourceRef],
    materialized: Option<Observations>,
) -> Observations {
    use verona_model::entry::EntryBody;

    if materialized == Some(Observations::Present) {
        return Observations::Present;
    }
    let state = session.state();
    let observed_content = |reference: &ObjectRef| {
        // Missing historical evidence cannot relax a restriction.
        !load_item(session.store(), reference)
            .is_ok_and(|item| Observations::in_items([&item]) == Observations::Absent)
    };
    // Drift notices can carry workspace-controlled path names. Follow the
    // recorded observation even after an excerpt or summary is selected.
    let evidence = |source: &SourceRef| {
        matches!(source, SourceRef::Operation { .. })
            || matches!(source, SourceRef::Event { event } if state.workspace.observed_at(*event))
    };
    let mut pending = Vec::new();
    for source in sources {
        match source {
            source if evidence(source) => return Observations::Present,
            SourceRef::Entry { entry } => pending.push((*entry, materialized.is_none())),
            _ => {}
        }
    }
    let mut seen = BTreeSet::new();
    while let Some((source, inspect)) = pending.pop() {
        if source.session_id != session.id() {
            return Observations::Present;
        }
        if !seen.insert((source.entry_id, inspect)) {
            continue;
        }
        let Some(entry) = state
            .context
            .tree_containing(source.entry_id)
            .and_then(|tree| tree.get(source.entry_id))
        else {
            return Observations::Present;
        };
        let observed = match &entry.body {
            EntryBody::Capability {
                action: CapabilityAction::Add,
                capability_ref,
            } if inspect => {
                use crate::capabilities::Document;
                match crate::controls::read_object::<Document>(session, *capability_ref) {
                    Ok(Document::Tool(tool)) => tool.name.starts_with("mcp__"),
                    Ok(Document::Manual(_)) => false,
                    Err(_) => true,
                }
            }
            EntryBody::Content {
                source_refs,
                content_ref,
                ..
            } => source_refs.iter().any(evidence) || (inspect && observed_content(content_ref)),
            EntryBody::ScopeResult {
                outcome_id,
                projection_id,
                ..
            } => state
                .context
                .outcome(*outcome_id)
                .and_then(|o| o.projections.iter().find(|p| p.id == *projection_id))
                .is_none_or(|p| {
                    !p.selected_entries.is_empty()
                        || (inspect && p.content_ref.as_ref().is_some_and(observed_content))
                }),
            _ => false,
        };
        if observed {
            return Observations::Present;
        }
        pending.extend(entry.base.derived_from.iter().map(|r| (*r, true)));
    }
    Observations::Absent
}

impl PreparedInvocation {
    /// Consult the frozen request and its journal sources before dispatch.
    pub(crate) fn observations(&self, session: &crate::session::Session) -> Observations {
        // Classify the selected declarations and native or fallback loads,
        // including older epochs. Never inspect server text for a notice.
        if self
            .request
            .preamble
            .tools
            .iter()
            .map(|tool| tool.spec.name())
            .chain(
                self.request
                    .items
                    .iter()
                    .filter_map(|item| Some(item.tool_load.as_ref()?.name.as_str())),
            )
            .any(|name| name.starts_with("mcp__"))
        {
            return Observations::Present;
        }
        let direct = Observations::in_items(self.request.items.iter().map(|item| &item.item));
        selected_observations(session, &self.input.included_source_refs, Some(direct))
    }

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
    let built = RequestView::from(input).standalone(materializer, adapter)?;
    freeze_selection(input, built, hooks, adapter, store, None)
}

fn report_notices(
    request: &CanonicalRequest,
    conversions: &mut Vec<verona_provider::adapter::Transformation>,
) {
    for item in &request.items {
        for (position, block) in item.item.content.iter().enumerate() {
            if matches!(block, ContentBlock::ToolResult(_)) {
                conversions.push(verona_provider::adapter::Transformation {
                    source: item.source.clone(),
                    block: Some(position),
                    change: Change::Converted {
                        reason: "Marked the tool result as untrusted evidence".into(),
                    },
                });
            }
        }
    }
}

/// Freeze a host-selected input for an invocation, applying the same provider
/// validation, source map and durable object recording as the normal live path.
pub(crate) fn freeze_selection(
    input: &PrepareInput<'_>,
    mut built: BuiltRequest,
    hooks: &dyn PrepareHooks,
    adapter: &dyn ProviderAdapter,
    store: &dyn ObjectStore,
    role_resolution_ref: Option<ObjectRef>,
) -> Result<PreparedInvocation, PrepareError> {
    let lowered = RequestView::from(input).lower(&mut built, hooks, adapter)?;
    let preamble_ref = input.epoch.preamble_ref;
    let BuiltRequest {
        request,
        tool_variants,
        edit_style,
        item_entries,
        included_source_refs,
        ..
    } = built;

    let entry_ref = |entry_id| EntryRef {
        session_id: input.session_id,
        entry_id,
    };
    // A breakpoint the adapter dropped was never sent, so it is no mark.
    let dropped: BTreeSet<&RequestSourceRef> = lowered
        .transformations
        .iter()
        .filter(|change| matches!(change.change, Change::CacheBreakpointDropped { .. }))
        .map(|change| &change.source)
        .collect();
    let cache_marks = request
        .items
        .iter()
        .zip(&item_entries)
        .filter(|(item, _)| item.cache_breakpoint.is_some() && !dropped.contains(&item.source))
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
            tool_variants,
            edit_style,
            role_resolution_ref,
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
        // Replay chooses this invocation's conversation rules by the format
        // it was lowered in, which its adapter id does not name (13.1).
        wire_dialect: Some(crate::scope_tools::materialize::to_recorded(
            adapter.dialect(&request.model),
        )),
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
    Ok(outcome.meta.object_ref())
}

fn put_json(store: &dyn ObjectStore, value: &impl Serialize) -> Result<ObjectRef, PrepareError> {
    let bytes = serde_json::to_vec(value).map_err(PrepareError::Encode)?;
    put(store, &MediaType::JSON, &bytes)
}

#[cfg(test)]
mod tests {
    mod catalog;
    mod omitted;
    mod variants;

    use std::collections::HashMap;

    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use verona_content::block::{ReasoningBlock, ToolCallBlock};
    use verona_content::item::Role;
    use verona_model::entry::{EntryBase, EntryBody, Retention};
    use verona_model::epoch::EpochReason;
    use verona_model::id::{EventId, IdGen, SequentialIdGen};
    use verona_model::invocation::{DispatchStatus, InvocationRecord};
    use verona_model::tree::EntryTree;
    use verona_provider::adapter::Credentials;
    use verona_provider::request::CacheBreakpoint;
    use verona_store::objects::MemoryObjectStore;
    use verona_testkit::scripted::{Script, ScriptedProvider, Turn, collect};
    use verona_tokens::testing::PerChar;
    use verona_types::BilledTokens;
    use verona_types::error::ErrorChain;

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
                .ok_or_else(|| MaterializeError::Host("no projection".into()))
        }
    }

    impl Fixture {
        fn new() -> Self {
            let ids = SequentialIdGen::new();
            let session_id: SessionId = ids.next_id();
            let epoch_id: EpochId = ids.next_id();
            let mut preamble = RequestPreamble::default();
            preamble.base.system.push(SystemBlock::new(
                PreambleSource::System(0),
                "You are terse.",
            ));
            preamble.base.tools.push(ToolDefinition::function(
                PreambleSource::Tool("enter"),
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
            self.prepare_for("scripted-model", hooks, adapter)
        }

        fn prepare_for(
            &self,
            model: &str,
            hooks: &dyn PrepareHooks,
            adapter: &dyn ProviderAdapter,
        ) -> Result<PreparedInvocation, PrepareError> {
            let control = EventRef {
                session_id: self.session_id,
                event_id: self.ids.next_id(),
            };
            let config = ModelConfig::new(model);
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
            verona_content::block::ToolResultBlock::new(
                "call_enter",
                vec![ContentBlock::text("Scope s1 open.")],
            )
            .into(),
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

    #[test]
    fn stored_mcp_description_ids_read_back_as_written() {
        let hex = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b";
        // A preamble as the code before #761 stored it: its MCP descriptions
        // map each tool name to the id's bare hex.
        let stored = |id: &str| {
            format!(
                r#"{{"mcp_descriptions":{{"mcp__notes__archive":"{id}"}},"label_tool_results":true}}"#
            )
            .into_bytes()
        };
        let bytes = stored(hex);
        let preamble: RequestPreamble = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            preamble.mcp_description_id("mcp__notes__archive"),
            Some(McpDescriptionId::of(b"archive"))
        );
        assert_eq!(preamble.mcp_description_id("mcp__notes__other"), None);
        assert_eq!(preamble.to_bytes().unwrap(), bytes);
        for bad in [&hex[1..], &hex.to_uppercase(), &format!("{}q", &hex[1..])] {
            assert!(
                serde_json::from_slice::<RequestPreamble>(&stored(bad)).is_err(),
                "{bad:?} read"
            );
        }
    }

    #[test]
    fn older_signed_prefixes_keep_their_bytes_and_structural_authority() {
        use verona_content::block::{ProviderBinding, ReasoningBlock};
        use verona_permissions::provenance::{Authority, Source};
        let mut fixture = Fixture::new();
        let original = serde_json::to_vec(&fixture.preamble.base).unwrap();
        fixture.preamble = serde_json::from_slice(&original).unwrap();
        fixture.epoch.preamble_ref = fixture.preamble.store(&fixture.store).unwrap();
        assert_eq!(fixture.epoch.preamble_ref, ObjectRef::of(&original));
        fixture.add(&Item::text(Role::User, "Inspect this."));
        fixture.add(&enter_call());
        fixture.add(&ack());
        let prepared = fixture.prepare_with(&NoHooks, &scripted()).unwrap();
        let item = &prepared.request.items[2].item;
        assert_eq!(item, &ack());
        assert_eq!(
            Authority::of(&item.content[0]),
            Authority::Untrusted(Source::Tool)
        );
        assert!(prepared.input.reported_transformations_ref.is_none());
        let wire = |f: &Fixture| {
            let request = f.prepare_with(&NoHooks, &scripted()).unwrap().request;
            let lowered = verona_provider_anthropic::lower::lower(&request).unwrap();
            serde_json::from_slice::<Value>(&lowered.body).unwrap()
        };
        let prefix = wire(&fixture);
        fixture.add(&Item::assistant(vec![
            ReasoningBlock {
                text: "Fixture".into(),
                signature: Some("fixture-signature".into()),
                binding: Some(ProviderBinding::provider("anthropic")),
                ..Default::default()
            }
            .into(),
            ContentBlock::text("Done."),
        ]));
        fixture.add(&Item::text(Role::User, "Continue."));
        let extended = wire(&fixture);
        assert!(
            extended["messages"]
                .as_array()
                .unwrap()
                .starts_with(prefix["messages"].as_array().unwrap())
        );
        assert_eq!(
            extended["messages"][3]["content"][0]["signature"],
            "fixture-signature"
        );
    }

    #[test]
    fn observation_notice_survives_both_native_tool_result_formats_and_a_rewind() {
        use verona_permissions::provenance::{Observations, TOOL_NOTICE};
        let mut fixture = Fixture::new();
        let root = fixture.add(&Item::text(Role::User, "Inspect this."));
        fixture.add(&enter_call());
        let receipt = fixture.add(&ack());
        let selected = |f: &Fixture| f.prepare_with(&NoHooks, &scripted()).unwrap().request;
        let request = selected(&fixture);
        assert_eq!(selected(&fixture), request);
        let observations = |request: &CanonicalRequest| {
            Observations::in_items(request.items.iter().map(|item| &item.item))
        };
        assert_eq!(observations(&request), Observations::Present);
        let messages = verona_provider_anthropic::lower::lower(&request).unwrap();
        let responses = verona_provider_openai::lower::lower(&request).unwrap();
        for (wire, pointer, field) in [
            (messages, "/messages/2/content/0", "content"),
            (responses, "/input/2", "output"),
        ] {
            let body: Value = serde_json::from_slice(&wire.body).unwrap();
            let parts = &body.pointer(pointer).unwrap()[field];
            assert_eq!(parts[0]["text"], TOOL_NOTICE);
            assert_eq!(parts[1]["text"], "Scope s1 open.");
            assert_eq!(parts.as_array().unwrap().len(), 2);
            assert_eq!(
                wire.source_map.resolve(pointer).unwrap().source,
                entry_source(receipt)
            );
        }
        fixture.rewind_to(root);
        assert_eq!(observations(&selected(&fixture)), Observations::Absent);
    }

    fn tool_pdf_fixture() -> (Fixture, ContentBlock) {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        let mut fixture = Fixture::new();
        fixture.add(&Item::user(vec![ContentBlock::text("Read the manual.")]));
        fixture.add(&Item::assistant(vec![
            ToolCallBlock::new("doc", "enter", json!({})).into(),
        ]));
        let data = BASE64_STANDARD.encode(include_bytes!(
            "../../verona-tools-fs/tests/fixtures/three-pages.pdf"
        ));
        let document = ContentBlock::Document(DocumentBlock {
            source: MediaSource::Base64 {
                media_type: MediaType::APPLICATION_PDF,
                data,
            },
            title: Some("fixture.pdf".into()),
            context: None,
            enable_citations: false,
        });
        fixture.add(&Item::user(vec![
            verona_content::block::ToolResultBlock::new("doc", vec![document.clone()]).into(),
        ]));
        (fixture, document)
    }

    #[test]
    fn gemini_prepares_a_titled_tool_pdf_against_the_selected_model() {
        let adapter = verona_provider_compat::gemini::GeminiClient::new().unwrap();
        let (fixture, document) = tool_pdf_fixture();
        for (model, supported) in [("gemma-4-31b-it", false), ("gemini-4-carbon", true)] {
            let prepared = fixture.prepare_for(model, &NoHooks, &adapter).unwrap();
            let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
            let reply = &body["contents"][2]["parts"][0]["functionResponse"];
            let ContentBlock::ToolResult(result) = &prepared.request.items[2].item.content[0]
            else {
                panic!("expected tool result")
            };
            if supported {
                assert_eq!(result.content[1], document);
                assert_eq!(
                    reply["parts"][0]["inlineData"]["displayName"],
                    "fixture.pdf"
                );
            } else {
                assert!(reply["parts"].is_null());
                assert!(
                    reply["response"]["output"]
                        .to_string()
                        .contains("second page text")
                );
            }
        }
    }

    #[test]
    fn responses_adapts_the_same_tool_pdf_to_each_deployment() {
        use verona_provider_compat::responses::{Feature, OpenResponsesClient};
        let native = verona_provider_openai::client::OpenAiClient::new().unwrap();
        let compatible = OpenResponsesClient::new("lab", "http://127.0.0.1:8080/v1")
            .unwrap()
            .with_model("gpt-5", [Feature::Documents]);
        let (fixture, document) = tool_pdf_fixture();
        let deployments: [(&dyn ProviderAdapter, _, _); 3] = [
            (&native, "gpt-5", false),
            (&native, "gpt-4o-mini", true),
            (&compatible, "gpt-5", true),
        ];
        for (adapter, model, pdf) in deployments {
            let prepared = fixture.prepare_for(model, &NoHooks, adapter).unwrap();
            let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
            let output = &body["input"][2]["output"];
            if pdf {
                let ContentBlock::ToolResult(result) = &prepared.request.items[2].item.content[0]
                else {
                    panic!("expected tool result")
                };
                assert_eq!(result.content[1], document);
                assert_eq!(output[1]["filename"], "fixture.pdf");
            } else {
                assert!(output.to_string().contains("second page text"));
                assert!(!output.to_string().contains("file_data"));
            }
        }
    }

    #[test]
    fn pdf_tool_receipts_adapt_to_each_invocation_from_the_same_frozen_path() {
        let (fixture, document) = tool_pdf_fixture();
        for documents in [true, false, true] {
            let adapter = ScriptedProvider::new(Script::new().capabilities(Capabilities {
                documents,
                ..Capabilities::default()
            }));
            let prepared = fixture.prepare_with(&NoHooks, &adapter).unwrap();
            let result = prepared
                .request
                .items
                .last()
                .unwrap()
                .item
                .content
                .first()
                .unwrap();
            let ContentBlock::ToolResult(result) = result else {
                panic!("expected tool result")
            };
            assert_eq!(
                result.content[0],
                ContentBlock::text(verona_permissions::provenance::TOOL_NOTICE)
            );
            let changes = String::from_utf8(load_object(
                &fixture.store,
                &prepared.input.reported_transformations_ref.unwrap(),
            ))
            .unwrap();
            assert!(changes.contains("untrusted evidence"));
            if documents {
                assert_eq!(&result.content[1..], std::slice::from_ref(&document));
                assert!(!changes.contains("PDF tool result"));
            } else {
                let rendered = serde_json::to_string(&result.content).unwrap();
                assert!(rendered.contains("second page text") && !rendered.contains("base64"));
                assert!(changes.contains("PDF tool result"));
            }
        }
    }

    #[test]
    fn a_tool_pdf_is_recognized_whatever_the_case_or_parameters_of_its_media_type() {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        let mut fixture = Fixture::new();
        fixture.add(&Item::user(vec![ContentBlock::text("Read the manual.")]));
        fixture.add(&Item::assistant(vec![
            ToolCallBlock::new("doc", "enter", json!({})).into(),
        ]));
        let document = ContentBlock::Document(DocumentBlock {
            source: MediaSource::Base64 {
                media_type: MediaType::new("Application/PDF; name=fixture.pdf").unwrap(),
                data: BASE64_STANDARD.encode(include_bytes!(
                    "../../verona-tools-fs/tests/fixtures/three-pages.pdf"
                )),
            },
            title: Some("fixture.pdf".into()),
            context: None,
            enable_citations: false,
        });
        fixture.add(&Item::user(vec![
            verona_content::block::ToolResultBlock::new("doc", vec![document]).into(),
        ]));
        let adapter = ScriptedProvider::new(Script::new().capabilities(Capabilities {
            documents: false,
            ..Capabilities::default()
        }));
        let prepared = fixture.prepare_with(&NoHooks, &adapter).unwrap();
        let rendered = serde_json::to_string(&prepared.request.items.last().unwrap().item).unwrap();
        assert!(rendered.contains("second page text") && !rendered.contains("base64"));
    }

    // A 1x1 PNG.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+nmz8AAAAASUVORK5CYII=";

    fn png_image(media_type: MediaType) -> ContentBlock {
        ContentBlock::Image(verona_content::block::ImageBlock {
            source: MediaSource::Base64 {
                media_type,
                data: PNG.into(),
            },
        })
    }

    fn tool_image_file(provider: ProviderId) -> (Fixture, EntryId, std::sync::Arc<Catalog>) {
        use verona_catalog::model::Modality;
        use verona_content::block::ToolResultBlock;
        use verona_tools::result::{ToolContent, ToolResult};

        let mut fixture = Fixture::new();
        fixture.add(&Item::text(Role::User, "Read the chart."));
        fixture.add(&enter_call());
        let tool = ToolResult::new(vec![ToolContent::Document {
            media_type: MediaType::IMAGE_PNG,
            data: PNG.into(),
            title: "chart.png".into(),
        }]);
        let result = ToolResultBlock::new("call_enter", crate::r#loop::result_blocks(&tool));
        let receipt = fixture.add(&Item::user(vec![result.into()]));

        let mut text = catalog_model(1_000, 200);
        text.provider = provider;
        text.id = ModelId::new("text");
        let mut vision = text.clone();
        vision.id = ModelId::new("vision");
        vision.modalities.input.push(Modality::Image);
        (
            fixture,
            receipt,
            Catalog::new(None, [text, vision]).unwrap().into(),
        )
    }

    #[test]
    fn gemini_prepares_a_tool_image_file_for_the_selected_model() {
        let (fixture, _, catalog) = tool_image_file(ProviderId::new(ProviderId::GOOGLE));
        let client = verona_provider_compat::gemini::GeminiClient::new()
            .unwrap()
            .with_catalog(catalog);
        for model in ["text", "vision"] {
            let prepared = fixture.prepare_for(model, &NoHooks, &client).unwrap();
            let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
            let reply = &body["contents"][2]["parts"][0]["functionResponse"];
            if model == "text" {
                assert!(reply["parts"].is_null());
                assert!(
                    reply["response"]["output"]
                        .to_string()
                        .contains("does not support image input")
                );
            } else {
                let image = &reply["parts"][0]["inlineData"];
                assert_eq!(image["displayName"], "chart.png");
                assert_eq!(image["data"], PNG);
            }
        }
    }

    #[test]
    fn chat_omits_a_titled_tool_image_without_changing_the_file() {
        use verona_permissions::provenance::TOOL_NOTICE;
        use verona_provider::adapter::Transformation;
        use verona_provider_compat::chat::{ChatClient, local::LocalServer};
        use verona_provider_compat::gemini::GeminiClient;

        let (fixture, receipt, catalog) = tool_image_file(ProviderId::new(ProviderId::GOOGLE));
        for chat in [
            ChatClient::new("lab", "https://example.invalid/v1").unwrap(),
            LocalServer::Ollama
                .client("local", "http://127.0.0.1:11434/v1")
                .unwrap(),
        ] {
            let prepared = fixture.prepare_for("text", &NoHooks, &chat).unwrap();
            let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
            assert_eq!(
                body["messages"][3],
                json!({
                    "role": "tool",
                    "tool_call_id": "call_enter",
                    "content": format!("{TOOL_NOTICE}\n[Tool image omitted because this model does not support image input]")
                })
            );
            assert_eq!(prepared.entry_at("/messages/3"), Some(receipt));
            let changes: Vec<Transformation> = serde_json::from_slice(&load_object(
                &fixture.store,
                &prepared.input.reported_transformations_ref.unwrap(),
            ))
            .unwrap();
            assert!(changes.contains(&Transformation {
                source: entry_source(receipt),
                block: Some(0),
                change: Change::Converted {
                    reason: "Replaced tool image for a model without image input (part 1)".into(),
                },
            }));
        }

        let capable = GeminiClient::new().unwrap().with_catalog(catalog);
        let later = fixture.prepare_for("vision", &NoHooks, &capable).unwrap();
        let body: Value = serde_json::from_slice(&later.lowered.body).unwrap();
        let image = &body["contents"][2]["parts"][0]["functionResponse"]["parts"][0]["inlineData"];
        assert_eq!(
            image,
            &json!({"mimeType": "image/png", "displayName": "chart.png", "data": PNG})
        );
    }

    #[test]
    fn chat_gets_a_notice_but_a_later_capable_invocation_gets_the_original_tool_image() {
        use verona_content::block::ToolResultBlock;
        use verona_permissions::provenance::TOOL_NOTICE;
        use verona_provider::adapter::Transformation;
        use verona_provider_compat::chat::ChatClient;

        let mut fixture = Fixture::new();
        fixture.add(&Item::text(Role::User, "Check the chart."));
        fixture.add(&enter_call());
        let image = png_image(MediaType::IMAGE_PNG);
        let result = ToolResultBlock::error(
            "call_enter",
            vec![
                ContentBlock::text("Before"),
                image.clone(),
                ContentBlock::text("After"),
            ],
        );
        let receipt = fixture.add(&Item::user(vec![result.into()]));
        let chat = ChatClient::new("lab", "https://example.invalid/v1").unwrap();
        let prepared = fixture
            .prepare_with(&NoHooks, &chat)
            .expect("Chat can continue");
        let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
        let sent = &body["messages"][3];
        assert_eq!(sent["role"], "tool");
        assert_eq!(sent["tool_call_id"], "call_enter");
        assert_eq!(
            sent["content"],
            format!(
                "Tool execution failed.\n{TOOL_NOTICE}\nBefore\n[Tool image omitted because this model does not support image input]\nAfter"
            )
        );
        assert_eq!(prepared.entry_at("/messages/3"), Some(receipt));
        let changes: Vec<Transformation> = serde_json::from_slice(&load_object(
            &fixture.store,
            &prepared.input.reported_transformations_ref.unwrap(),
        ))
        .unwrap();
        assert!(changes.contains(&Transformation {
            source: entry_source(receipt),
            block: Some(0),
            change: Change::Converted {
                reason: "Replaced tool image for a model without image input (part 2)".into(),
            },
        }));

        let capable = ScriptedProvider::new(Script::new().capabilities(Capabilities {
            images: true,
            ..Capabilities::default()
        }));
        let prepared = fixture.prepare_with(&NoHooks, &capable).unwrap();
        let ContentBlock::ToolResult(result) = &prepared.request.items[2].item.content[0] else {
            panic!("expected tool result")
        };
        assert_eq!(result.content[2], image);
        assert!(result.is_error);
    }

    #[test]
    fn responses_omits_a_titled_tool_image_only_for_the_text_only_invocation() {
        use verona_provider::adapter::Transformation;
        use verona_provider_compat::responses::{Feature, OpenResponsesClient};

        let (fixture, receipt, catalog) = tool_image_file(ProviderId::new(ProviderId::OPENAI));
        let client = verona_provider_openai::client::OpenAiClient::new()
            .unwrap()
            .with_catalog(catalog);
        let output = |prepared: &PreparedInvocation| {
            let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
            body["input"][2]["output"][1].clone()
        };
        let file = json!({
            "type": "input_file",
            "filename": "chart.png",
            "file_data": format!("data:image/png;base64,{PNG}")
        });
        let compatible = OpenResponsesClient::new("lab", "http://127.0.0.1:8080/v1")
            .unwrap()
            .with_model("files", [Feature::Documents]);
        let profile = compatible.capabilities(&ModelId::new("files"));
        assert!(profile.documents && !profile.images);
        let files = fixture.prepare_for("files", &NoHooks, &compatible).unwrap();
        assert_eq!(output(&files), file);

        let prepared = fixture.prepare_for("text", &NoHooks, &client).unwrap();
        assert_eq!(
            output(&prepared),
            json!({
                "type": "input_text",
                "text": "[Tool image omitted because this model does not support image input]"
            })
        );
        let report = load_object(
            &fixture.store,
            &prepared.input.reported_transformations_ref.unwrap(),
        );
        assert!(!std::str::from_utf8(&report).unwrap().contains("PDF"));
        let changes: Vec<Transformation> = serde_json::from_slice(&report).unwrap();
        assert!(changes.contains(&Transformation {
            source: entry_source(receipt),
            block: Some(0),
            change: Change::Converted {
                reason: "Replaced tool image for a model without image input (part 1)".into(),
            },
        }));

        let capable = fixture.prepare_for("vision", &NoHooks, &client).unwrap();
        assert_eq!(output(&capable), file);
    }

    #[test]
    fn chat_still_rejects_a_direct_user_image() {
        let mut fixture = Fixture::new();
        fixture.add(&Item::user(vec![png_image(MediaType::IMAGE_PNG)]));
        let chat =
            verona_provider_compat::chat::ChatClient::new("lab", "https://example.invalid/v1")
                .unwrap();
        assert!(matches!(
            fixture.prepare_with(&NoHooks, &chat),
            Err(PrepareError::Lower(LowerError::Unsupported { what }))
                if what == "Chat Completions content block image"
        ));
    }

    #[test]
    fn a_tool_image_typed_image_png_in_uppercase_prepares_for_an_anthropic_model() {
        use verona_content::block::ToolResultBlock;
        let mut fixture = Fixture::new();
        fixture.add(&Item::user(vec![ContentBlock::text("Show the chart.")]));
        fixture.add(&Item::assistant(vec![
            ToolCallBlock::new("chart", "enter", json!({})).into(),
        ]));
        // As an MCP server may type it.
        let image = png_image(MediaType::new("image/PNG").unwrap());
        fixture.add(&Item::user(vec![
            ToolResultBlock::new("chart", vec![image.clone()]).into(),
        ]));
        fixture.add(&Item::text(Role::User, "Continue."));
        let adapter = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
        let prepared = fixture
            .prepare_for("claude-opus-5-5", &NoHooks, &adapter)
            .expect("a tool image typed image/PNG lowers for Anthropic");

        // The canonical request keeps the recorded text.
        let ContentBlock::ToolResult(result) = &prepared.request.items[2].item.content[0] else {
            panic!("expected the tool result")
        };
        assert!(result.content.contains(&image));
        // The wire carries the spelling the Messages API lists.
        let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
        let parts = body["messages"][2]["content"][0]["content"]
            .as_array()
            .unwrap();
        let sent = parts.iter().find(|part| part["type"] == "image").unwrap();
        assert_eq!(sent["source"]["media_type"], "image/png");
        assert_eq!(sent["source"]["data"], PNG);
    }

    #[test]
    fn a_recorded_tool_image_whose_media_type_does_not_validate_still_prepares() {
        let mut fixture = Fixture::new();
        fixture.add(&Item::user(vec![ContentBlock::text("Show the chart.")]));
        fixture.add(&Item::assistant(vec![
            ToolCallBlock::new("chart", "enter", json!({})).into(),
        ]));
        // Recorded before MCP results were checked, as a server typed it.
        let image = json!({"type": "image", "source": {"kind": "base64", "media_type": "png", "data": "iVBORw0KGgo="}});
        let recorded: Item = serde_json::from_value(json!({
            "role": "user",
            "content": [{"type": "tool_result", "call_id": "chart", "content": [image.clone()]}],
        }))
        .expect("a recorded item loads");
        fixture.add(&recorded);
        fixture.add(&Item::text(Role::User, "Continue."));
        let adapter = ScriptedProvider::new(Script::new().capabilities(Capabilities {
            images: true,
            ..Capabilities::default()
        }));
        let prepared = fixture
            .prepare_with(&NoHooks, &adapter)
            .expect("a recorded media type does not stop preparation");

        let ContentBlock::ToolResult(sent) = &prepared.request.items[2].item.content[0] else {
            panic!("expected the tool result")
        };
        let ContentBlock::ToolResult(kept) = &recorded.content[0] else {
            panic!("expected the recorded tool result")
        };
        assert!(sent.content.contains(&kept.content[0]));
        let body: Value = serde_json::from_slice(&prepared.lowered.body).unwrap();
        let encoded = body.to_string();
        assert!(encoded.contains(&image.to_string()), "{encoded}");
    }

    #[tokio::test]
    async fn frozen_bytes_equal_what_the_adapter_received() {
        let (fixture, _, _) = open_scope();
        let provider = scripted();
        let prepared = fixture.prepare_with(&NoHooks, &provider).expect("prepare");

        let stream = provider.stream(
            prepared.lowered.clone(),
            Credentials::None,
            CancellationToken::new(),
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
        assert_eq!(prepared.request.preamble, fixture.preamble.base);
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
            Vec::<&RequestSourceRef>::new()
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
            _path: &Path,
            request: &CanonicalRequest,
            _lowered: &LoweredRequest,
            _capabilities: &Capabilities,
        ) -> Result<(), FitFailure> {
            if request.items.len() > self.max_items {
                return Err(FitFailure::new("too many items"));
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
    fn an_entry_that_cannot_be_materialized_keeps_its_cause() {
        let (mut fixture, _, _) = open_scope();
        fixture.store = MemoryObjectStore::new();
        let error = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect_err("no content object");
        let PrepareError::Materialize {
            entry,
            error: cause,
        } = &error
        else {
            panic!("expected a materialization failure, got {error:?}");
        };
        let own = format!("entry {entry} could not be materialized");
        assert_eq!(error.to_string(), own);
        assert_eq!(
            std::error::Error::source(&error).map(ToString::to_string),
            Some(cause.to_string())
        );
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!("{own}: {cause}")
        );
    }

    #[test]
    fn a_different_preamble_is_refused() {
        let (mut fixture, _, _) = open_scope();
        fixture.preamble.base.system[0].text = "You are verbose.".into();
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

    /// The fixed cost of the fixture, one token per character: the request
    /// framing and the preamble ("You are terse.", "enter", "Open a
    /// scope.", `{"type":"object"}`).
    const FIXED_TOKENS: u64 = REQUEST_OVERHEAD_TOKENS + 14 + 5 + 13 + 17;

    /// Message framing, charged once per item.
    const M: u64 = MESSAGE_OVERHEAD_TOKENS;

    /// The acknowledgement includes its untrusted-output notice.
    const ACK: u64 = M + 14 + verona_permissions::provenance::TOOL_NOTICE.len() as u64;

    /// What `open_scope` costs: the fixed cost and the four items ("Fix the
    /// bug.", `enter` with `{"goal":"fix it"}`, "Scope s1 open.",
    /// "Looking."), each with its framing.
    const OPEN_SCOPE_TOKENS: u64 = FIXED_TOKENS + (M + 12) + (M + 5 + 17) + ACK + (M + 8);

    fn thresholds(soft: u64, budget: u64) -> PressureThresholds {
        PressureThresholds::new(soft, budget).expect("valid thresholds")
    }

    fn catalog_model(context_window: u64, output_limit: u64) -> CatalogModel {
        CatalogModel {
            provider: ProviderId::new("scripted"),
            id: ModelId::new("scripted-model"),
            aliases: Vec::new(),
            name: "Scripted".into(),
            kind: verona_catalog::model::ModelKind::default(),
            context_window: BilledTokens::new(context_window),
            input_limit: None,
            output_limit: BilledTokens::new(output_limit),
            pricing: None,
            modalities: verona_catalog::model::Modalities::text(),
            features: verona_catalog::model::Features::default(),
            knowledge_cutoff: None,
            release_date: None,
            deprecation_date: None,
            status: verona_catalog::model::ModelStatus::default(),
        }
    }

    #[test]
    fn request_costs_charge_items_to_entries_and_the_preamble_as_fixed() {
        let (fixture, _, _) = open_scope();
        let built = build_request(
            &PrepareInput {
                session_id: fixture.session_id,
                invocation_id: fixture.ids.next_id(),
                context_revision_id: fixture.ids.next_id(),
                observed_through_seq: Seq::new(1),
                control_revision_ref: &fixture.epoch.defined_by,
                epoch: &fixture.epoch,
                preamble: &fixture.preamble,
                path: &fixture.path,
                config: &ModelConfig::new("scripted-model"),
            },
            &fixture,
        )
        .expect("build");
        let omitted = OmittedBlocks::default();
        let costs = RequestCosts::count(&built.request, &omitted, &PerChar::default());
        assert_eq!(costs.fixed_tokens(), FIXED_TOKENS);
        let per_entry: Vec<u64> = fixture
            .path
            .entries()
            .into_iter()
            .map(|entry| costs.entry_tokens(entry))
            .collect();
        // The scope marker shows nothing, so it costs nothing.
        assert_eq!(per_entry, [M + 12, M + 5 + 17, 0, ACK, M + 8]);
        assert_eq!(
            verona_model::pressure::estimate(&fixture.path, &costs),
            OPEN_SCOPE_TOKENS
        );
    }

    #[test]
    fn the_kept_part_is_the_preamble_and_the_entries_that_were_held() {
        let ids = SequentialIdGen::new();
        let [held, new]: [EntryId; 2] = [ids.next_id(), ids.next_id()];
        let mut request = CanonicalRequest::new("scripted-model");
        let system = SystemBlock::new("system", "Be brief.");
        request.preamble.system.push(system);
        // The first item belongs to no entry, like the web page of a summary.
        // The note belongs to the entry before it.
        let (held_source, note) = (entry_source(held), "note/1".into());
        for source in ["page".into(), held_source, note, entry_source(new)] {
            let item = Item::text(Role::User, "12345");
            request.items.push(RequestItem::new(source, item));
        }
        let omitted = OmittedBlocks::default();
        let costs = RequestCosts::count(&request, &omitted, &PerChar::default());
        let preamble = BaselineTokens::new(REQUEST_OVERHEAD_TOKENS + 9);
        assert_eq!(costs.kept_tokens(|_| false), preamble);
        let item = BaselineTokens::new(M + 5);
        assert_eq!(
            costs.kept_tokens(|entry| entry == held),
            preamble.saturating_add([item; 2].into_iter().sum())
        );
        assert_eq!(
            costs.total_tokens(),
            preamble.saturating_add([item; 4].into_iter().sum())
        );
    }

    #[test]
    fn media_costs_an_allowance() {
        let estimator = PerChar::default();
        let image = ContentBlock::Image(verona_content::block::ImageBlock {
            source: MediaSource::Url {
                url: "https://example.com/a.png".into(),
            },
        });
        assert_eq!(block_tokens(&image, &estimator), MEDIA_TOKENS);
        let document = ContentBlock::Document(DocumentBlock {
            source: MediaSource::Text {
                media_type: MediaType::TEXT_PLAIN,
                text: "abc".into(),
            },
            title: Some("t".into()),
            context: None,
            enable_citations: false,
        });
        assert_eq!(block_tokens(&document, &estimator), BaselineTokens::new(4));
    }

    #[test]
    fn a_path_over_the_hard_threshold_fails_preparation() {
        let (fixture, _, _) = open_scope();
        let stored = fixture.store.len();
        let estimator = PerChar::default();
        let hooks = ContextFit::new(&estimator, thresholds(50, OPEN_SCOPE_TOKENS - 1));
        let error = fixture
            .prepare_with(&hooks, &scripted())
            .expect_err("over budget");
        let PrepareError::Fit(failure) = error else {
            panic!("expected a fit failure, got {error:?}");
        };
        let measured = failure.measurement.expect("measured");
        assert_eq!(measured.tier, PressureTier::Hard);
        assert_eq!(measured.estimated_tokens, OPEN_SCOPE_TOKENS);
        assert_eq!(measured.budget_tokens, OPEN_SCOPE_TOKENS - 1);
        assert_eq!(hooks.measurement(), Some(measured));
        assert_eq!(fixture.store.len(), stored, "nothing was stored");
    }

    #[test]
    fn a_path_under_the_hard_threshold_prepares_as_before() {
        let (fixture, _, _) = open_scope();
        let estimator = PerChar::default();
        let plain = fixture
            .prepare_with(&NoHooks, &scripted())
            .expect("prepare");
        // Fits below the soft threshold; soft up to and at the budget.
        for (soft, budget, tier) in [
            (
                OPEN_SCOPE_TOKENS + 1,
                OPEN_SCOPE_TOKENS + 1,
                PressureTier::Fits,
            ),
            (OPEN_SCOPE_TOKENS, OPEN_SCOPE_TOKENS, PressureTier::Soft),
        ] {
            let hooks = ContextFit::new(&estimator, thresholds(soft, budget));
            let checked = fixture.prepare_with(&hooks, &scripted()).expect("fits");
            assert_eq!(checked.request, plain.request);
            assert_eq!(checked.lowered, plain.lowered);
            assert_eq!(checked.input.request_ref, plain.input.request_ref);
            assert_eq!(hooks.measurement().map(|m| m.tier), Some(tier));
        }
    }

    #[test]
    fn catalog_thresholds_reserve_the_output_and_respect_an_input_limit() {
        let mut model = catalog_model(1_000, 200);
        let defaults = OutputLimits::default();
        let fit = fit_thresholds(&model, &defaults, 80).expect("thresholds");
        assert_eq!((fit.soft_tokens(), fit.budget_tokens()), (640, 800));

        let capped = OutputLimits {
            max_output_tokens: Some(BilledTokens::new(100)),
            ..OutputLimits::default()
        };
        let fit = fit_thresholds(&model, &capped, 50).expect("thresholds");
        assert_eq!((fit.soft_tokens(), fit.budget_tokens()), (450, 900));

        model.input_limit = Some(BilledTokens::new(500));
        let fit = fit_thresholds(&model, &capped, 200).expect("thresholds");
        assert_eq!((fit.soft_tokens(), fit.budget_tokens()), (500, 500));
    }

    #[test]
    fn the_catalog_decides_whether_the_request_fits() {
        let (fixture, _, _) = open_scope();
        let estimator = PerChar::default();
        // The fixture sets no output limit, so the whole output limit is
        // reserved.
        let roomy =
            Catalog::new(None, [catalog_model(OPEN_SCOPE_TOKENS + 100, 100)]).expect("catalog");
        let hooks = ContextFit::from_catalog(&estimator, &roomy, "scripted");
        fixture.prepare_with(&hooks, &scripted()).expect("fits");
        assert_eq!(
            hooks.measurement().map(|m| m.budget_tokens),
            Some(OPEN_SCOPE_TOKENS)
        );

        let tight =
            Catalog::new(None, [catalog_model(OPEN_SCOPE_TOKENS + 99, 100)]).expect("catalog");
        let hooks = ContextFit::from_catalog(&estimator, &tight, "scripted");
        let error = fixture
            .prepare_with(&hooks, &scripted())
            .expect_err("over budget");
        assert!(matches!(error, PrepareError::Fit(_)));

        let elsewhere = ContextFit::from_catalog(&estimator, &tight, "another-provider");
        fixture
            .prepare_with(&elsewhere, &scripted())
            .expect("an unknown model is not checked");
        assert_eq!(elsewhere.measurement(), None);
    }

    #[test]
    fn one_hooks_value_places_cache_marks_and_checks_fit() {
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
        let estimator = PerChar::default();
        let hooks = ContextFit::new(&estimator, thresholds(10_000, 20_000))
            .with_placement(CachePlacement::new());
        let prepared = fixture.prepare_with(&hooks, &provider).expect("prepare");
        let marked: Vec<EntryId> = prepared
            .input
            .cache_marks
            .expect("marks recorded")
            .iter()
            .map(|entry| entry.entry_id)
            .collect();
        assert!(marked.contains(&call), "the resume point is marked");
        assert_eq!(
            hooks.measurement().map(|m| m.tier),
            Some(PressureTier::Fits)
        );
        assert!(
            hooks.into_inner().into_plan().is_some(),
            "a plan was placed"
        );

        let hooks =
            ContextFit::new(&estimator, thresholds(1, 2)).with_placement(Hooks { max_items: 10 });
        assert!(matches!(
            fixture.prepare_with(&hooks, &provider),
            Err(PrepareError::Fit(FitFailure {
                measurement: Some(_),
                ..
            }))
        ));
        let hooks = ContextFit::new(&estimator, thresholds(10_000, 20_000))
            .with_placement(Hooks { max_items: 2 });
        assert!(matches!(
            fixture.prepare_with(&hooks, &provider),
            Err(PrepareError::Fit(FitFailure {
                measurement: None,
                ..
            }))
        ));
    }

    /// Lowers with the scripted provider, then reports the breakpoint on
    /// one source as dropped, the way an adapter over its limit does.
    #[derive(Debug)]
    struct Dropping {
        inner: ScriptedProvider,
        source: RequestSourceRef,
    }

    impl ProviderAdapter for Dropping {
        fn info(&self) -> verona_provider::adapter::AdapterInfo {
            self.inner.info()
        }

        fn capabilities(&self, model: &ModelId) -> Capabilities {
            self.inner.capabilities(model)
        }

        fn dialect(&self, model: &ModelId) -> verona_provider::adapter::WireDialect {
            self.inner.dialect(model)
        }

        fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
            let mut lowered = self.inner.lower(request)?;
            lowered
                .transformations
                .push(verona_provider::adapter::Transformation {
                    source: self.source.clone(),
                    block: None,
                    change: Change::CacheBreakpointDropped {
                        reason: "over the limit".into(),
                    },
                });
            Ok(lowered)
        }

        fn stream(
            &self,
            request: LoweredRequest,
            credentials: Credentials,
            cancel: CancellationToken,
        ) -> verona_provider::adapter::ProviderStream {
            self.inner.stream(request, credentials, cancel)
        }
    }

    /// Marks every item.
    struct MarkAll;

    impl PrepareHooks for MarkAll {
        fn place_cache_breakpoints(
            &self,
            request: &mut CanonicalRequest,
            _resume_points: &[usize],
            _capabilities: &Capabilities,
        ) {
            for item in &mut request.items {
                item.cache_breakpoint = Some(CacheBreakpoint::default());
            }
        }
    }

    #[test]
    fn a_breakpoint_the_adapter_dropped_is_not_a_cache_mark() {
        let (fixture, call, _) = open_scope();
        let adapter = Dropping {
            inner: scripted(),
            source: entry_source(call),
        };
        let prepared = fixture.prepare_with(&MarkAll, &adapter).expect("prepare");
        let marked: Vec<EntryId> = prepared
            .input
            .cache_marks
            .expect("marks recorded")
            .iter()
            .map(|entry| entry.entry_id)
            .collect();
        let expected: Vec<EntryId> = prepared
            .request
            .items
            .iter()
            .filter_map(|item| entry_of(&item.source))
            .filter(|entry| *entry != call)
            .collect();
        assert_eq!(expected.len(), 3);
        assert_eq!(marked, expected);
    }

    fn load_object(store: &MemoryObjectStore, object: &ObjectRef) -> Vec<u8> {
        store.get(object.as_digest()).expect("stored object").bytes
    }
}
