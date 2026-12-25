//! The runtime resolver: from a role name to a provider, model and settings.
//!
//! Owned by #56: Role schema and runtime resolver.
//!
//! [`Resolver::resolve`] is a pure function of its inputs. Which providers
//! have working credentials and what each model supports come in through the
//! [`ProviderAvailability`] and [`ModelCatalog`] traits, so the same inputs
//! always give the same [`Resolution`], trace included.
//!
//! # How a role resolves
//!
//! 1. If a session override pins the role, the pinned provider and model are
//!    used. A pin whose provider is unavailable, or whose model fails the
//!    requirements, is an error rather than a silent fallback.
//! 2. Otherwise the providers in the role's priority order are tried in turn.
//!    A provider is skipped when it is unavailable, when it has no preference
//!    for the role (by name or by default), or when its preferred model fails
//!    the requirements or is ruled out by the provider's data policy. The
//!    first provider left serves the role.
//! 3. If every provider is skipped, the role's fallback is resolved the same
//!    way, and so on down the chain. A role met twice is a cycle and an error.
//!
//! The requirements a model must meet are those of the requested role and of
//! every role passed on the way down the fallback chain, so falling back never
//! loses a capability the requested role needs. The model's kind is checked
//! against the role being tried.
//!
//! A model the catalog does not know can serve only a role with no
//! requirements, since none can be checked.
//!
//! # Data policy
//!
//! A provider's [`DataPolicy`] can rule out a model that a preference or a
//! session override names (#1258). For an override that is an error. For a
//! preference the resolver tries its
//! [`policy_substitute`](RolePreference::policy_substitute) on the same
//! provider, which must meet the policy and the requirements too, and skips
//! the provider if that fails or if there is none. A model without a record
//! of its data retention is ruled out as well, for that reason.
//!
//! # Settings
//!
//! Parameters are layered key by key, each layer replacing the one before:
//! the default parameters of the roles in the chain (the requested role last,
//! so its defaults win), then the chosen preference's parameters, then a
//! session override's. The effort comes from the preference, unless the
//! override sets one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use verona_catalog::model::ModelKind;
use verona_types::{BilledTokens, ModelId, ProviderId, RoleId, escape::Escaped};

use crate::prefs::{
    DataPolicy, Params, PreferenceSource, PrioritySource, ProviderPreferences, ProviderPriority,
    RolePreference, SessionOverride, Settings,
};
use crate::role::{RoleDef, RoleRequirements};

/// Whether a provider can be called right now.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Availability {
    /// The provider has working credentials.
    Available,
    /// The provider cannot be called, for the reason given.
    Unavailable {
        /// Why, in words a person can read, such as "no API key".
        reason: String,
    },
}

/// Tells the resolver which providers can be called.
///
/// Implementations look at credentials (and, later, provider health). They
/// must answer the same way for the same provider within one resolution.
pub trait ProviderAvailability {
    /// Returns whether `provider` can be called.
    fn availability(&self, provider: &ProviderId) -> Availability;

    /// Check an exact registration after the provider passes its general
    /// availability check (#268). A provider with a single transport for
    /// every model needs no extra restriction. A host with model-specific
    /// backends can reject unavailable bindings without changing preferences.
    fn model_availability(
        &self,
        _provider: &ProviderId,
        _model: &ModelId,
        _kind: ModelKind,
    ) -> Availability {
        Availability::Available
    }
}

/// A set of providers with working credentials. Any other provider is
/// unavailable.
impl ProviderAvailability for BTreeSet<ProviderId> {
    fn availability(&self, provider: &ProviderId) -> Availability {
        if self.contains(provider) {
            Availability::Available
        } else {
            Availability::Unavailable {
                reason: "no credentials".to_owned(),
            }
        }
    }
}

/// What the resolver needs to know about a model to check a role's
/// requirements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    /// Whether the model is a language model or a decision model.
    pub kind: ModelKind,
    /// The model supports tool calls.
    pub tools: bool,
    /// The model accepts image input.
    pub vision: bool,
    /// The model supports extended reasoning.
    pub reasoning: bool,
    /// The context window, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<BilledTokens>,
}

impl ModelInfo {
    /// Lists what this model lacks to serve a role of `kind` with
    /// `requirements`. An empty list means the model qualifies.
    #[must_use]
    pub fn unmet(&self, kind: ModelKind, requirements: &RoleRequirements) -> Vec<Unmet> {
        let mut unmet = Vec::new();
        if self.kind != kind {
            unmet.push(Unmet::Kind {
                required: kind,
                found: self.kind,
            });
        }
        if requirements.tools && !self.tools {
            unmet.push(Unmet::Tools);
        }
        if requirements.vision && !self.vision {
            unmet.push(Unmet::Vision);
        }
        if requirements.reasoning && !self.reasoning {
            unmet.push(Unmet::Reasoning);
        }
        if let Some(required) = requirements.min_context
            && self.context_window.is_none_or(|found| found < required)
        {
            unmet.push(Unmet::Context {
                required,
                found: self.context_window,
            });
        }
        unmet
    }
}

/// Tells the resolver what a provider's model supports.
pub trait ModelCatalog {
    /// Returns what `model` on `provider` supports, or `None` if the catalog
    /// does not know it.
    fn model_info(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelInfo>;

    /// Returns the id that `provider` knows the model by, or `None` if the
    /// catalog does not know it. It differs from `model` when that is an alias
    /// of the catalog, which means nothing to the provider.
    fn model_id(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelId>;

    /// Returns how long `provider` keeps data to serve `model`, or `None`
    /// when there is no record. There can be one for a model that
    /// [`Self::model_info`] does not know.
    fn data_retention(&self, provider: &ProviderId, model: &ModelId) -> Option<Duration>;
}

/// A fixed table of models by provider and model id, without aliases or any
/// record of data retention.
impl ModelCatalog for BTreeMap<(ProviderId, ModelId), ModelInfo> {
    fn model_info(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelInfo> {
        self.get(&(provider.clone(), model.clone())).copied()
    }

    fn model_id(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelId> {
        self.contains_key(&(provider.clone(), model.clone()))
            .then(|| model.clone())
    }

    fn data_retention(&self, _provider: &ProviderId, _model: &ModelId) -> Option<Duration> {
        None
    }
}

/// Everything the resolver reads apart from availability and the catalog.
///
/// Each field is the result of merging the built-in, user, project and
/// session layers. Merging the layers is the config loader's job.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResolverInput {
    /// Every defined role by name.
    pub roles: BTreeMap<RoleId, RoleDef>,
    /// Each provider's preferences for the roles it serves.
    pub providers: BTreeMap<ProviderId, ProviderPreferences>,
    /// The order in which providers are tried.
    pub priority: ProviderPriority,
    /// Runtime pins of roles to a provider and model.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<RoleId, SessionOverride>,
}

/// A requirement a model does not meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "requirement", rename_all = "snake_case")]
pub enum Unmet {
    /// The model is of the wrong kind.
    Kind {
        /// The kind the role needs.
        required: ModelKind,
        /// The model's kind.
        found: ModelKind,
    },
    /// The model does not support tool calls.
    Tools,
    /// The model does not accept image input.
    Vision,
    /// The model does not support extended reasoning.
    Reasoning,
    /// The model's context window is too small or unknown.
    Context {
        /// The minimum the role needs.
        required: BilledTokens,
        /// The model's context window, when known.
        found: Option<BilledTokens>,
    },
}

impl fmt::Display for Unmet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kind { required, found } => {
                write!(f, "is a {found} model, but the role needs {required}")
            }
            Self::Tools => f.write_str("has no tool calls"),
            Self::Vision => f.write_str("has no image input"),
            Self::Reasoning => f.write_str("has no extended reasoning"),
            Self::Context {
                required,
                found: Some(found),
            } => write!(
                f,
                "has a {found}-token context, but the role needs {required}"
            ),
            Self::Context {
                required,
                found: None,
            } => write!(f, "has an unknown context, but the role needs {required}"),
        }
    }
}

/// Why a provider, or a session override, could not serve a role.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum SkipReason {
    /// The provider cannot be called.
    Unavailable {
        /// The reason the availability check gave.
        detail: String,
    },
    /// The provider has no preference for the role and no default.
    NoPreference,
    /// The catalog does not know the model, so the role's requirements
    /// cannot be checked.
    UnknownModel {
        /// The model the preference names.
        model: ModelId,
    },
    /// The model fails one or more of the role's requirements.
    RequirementsUnmet {
        /// The model the preference names.
        model: ModelId,
        /// What the model lacks.
        unmet: Vec<Unmet>,
    },
    /// The provider's [`DataPolicy`] asks for zero data retention, and the
    /// model needs retention or has no record of it (#1258).
    DataRetention(Box<RetentionConflict>),
}

/// A model that a policy of zero data retention rules out.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RetentionConflict {
    /// The provider whose policy applies.
    pub provider: ProviderId,
    /// The model that the policy rules out.
    pub model: ModelId,
    /// How long the provider keeps data to serve the model, or `None` when
    /// there is no record.
    pub needs: Option<Duration>,
}

impl fmt::Display for RetentionConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let model = &self.model;
        let retention = DataPolicy::key(&self.provider, DataPolicy::RETENTION);
        match self.needs {
            Some(period) => write!(
                f,
                "{model} needs {}-day data retention, which {retention} = \"zero\" rules out",
                period.as_secs().div_ceil(24 * 60 * 60)
            )?,
            None => write!(
                f,
                "the catalog does not say whether {model} needs data retention, so \
                 {retention} = \"zero\" rules it out"
            )?,
        }
        let approved = DataPolicy::key(&self.provider, DataPolicy::ZERO_RETENTION_MODELS);
        write!(f, " unless {approved} lists the model")
    }
}

impl SkipReason {
    /// Whether the user's data policy rules the model out. The model may
    /// otherwise be able to serve the role.
    #[must_use]
    pub fn is_data_policy(&self) -> bool {
        match self {
            Self::DataRetention(_) => true,
            Self::Unavailable { .. }
            | Self::NoPreference
            | Self::UnknownModel { .. }
            | Self::RequirementsUnmet { .. } => false,
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable { detail } => write!(f, "unavailable ({detail})"),
            Self::NoPreference => f.write_str("no preference for this role"),
            Self::UnknownModel { model } => {
                write!(
                    f,
                    "{model} is not in the catalog, so requirements cannot be checked"
                )
            }
            Self::RequirementsUnmet { model, unmet } => {
                write!(f, "{model} ")?;
                for (i, item) in unmet.iter().enumerate() {
                    if i > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{item}")?;
                }
                Ok(())
            }
            Self::DataRetention(conflict) => conflict.fmt(f),
        }
    }
}

/// One step the resolver took, recorded so a person can see why a role
/// resolved as it did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum TraceStep {
    /// The resolver started on a role, the requested one or a fallback.
    Role {
        /// The role being tried.
        role: RoleId,
        /// The kind of model it needs.
        kind: ModelKind,
        /// The requirements in force, including those of earlier roles in the
        /// chain.
        requirements: RoleRequirements,
        /// The providers that will be tried, in order.
        providers: Vec<ProviderId>,
        /// Where that order came from.
        priority: PrioritySource,
    },
    /// A session override pins the role.
    Override {
        /// The pinned role.
        role: RoleId,
        /// The pinned provider.
        provider: ProviderId,
        /// The pinned model.
        model: ModelId,
    },
    /// A provider was passed over.
    Skip {
        /// The role being tried.
        role: RoleId,
        /// The provider passed over.
        provider: ProviderId,
        /// Why.
        reason: SkipReason,
    },
    /// The provider's data policy rules out the model that it prefers, so the
    /// resolver tried the preference's
    /// [`policy_substitute`](RolePreference::policy_substitute).
    Substitute {
        /// The role being tried.
        role: RoleId,
        /// The provider.
        provider: ProviderId,
        /// The model tried instead.
        model: ModelId,
        /// Why the preferred model, which it names, is ruled out.
        reason: SkipReason,
    },
    /// No provider could serve a role, so the resolver moved to its fallback.
    Fallback {
        /// The role that could not be served.
        from: RoleId,
        /// The role tried next.
        to: RoleId,
    },
    /// A provider and model were chosen.
    Select {
        /// The role the choice serves.
        role: RoleId,
        /// The chosen provider.
        provider: ProviderId,
        /// The chosen model.
        model: ModelId,
        /// Where the choice came from.
        source: PreferenceSource,
        /// Whether the catalog knows the model. An unknown model is chosen
        /// only for a role with no requirements.
        known_model: bool,
    },
}

impl fmt::Display for TraceStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Role {
                role,
                kind,
                requirements,
                providers,
                priority,
            } => {
                write!(
                    f,
                    "role {role} ({kind}, requires {requirements}): try [{}] ({priority})",
                    join(providers)
                )
            }
            Self::Override {
                role,
                provider,
                model,
            } => write!(f, "  session override pins {role} to {provider}/{model}"),
            Self::Skip {
                provider, reason, ..
            } => write!(f, "  skip {provider}: {reason}"),
            Self::Substitute {
                provider,
                model,
                reason,
                ..
            } => write!(f, "  try {provider}/{model} instead: {reason}"),
            Self::Fallback { from, to } => write!(f, "fall back from {from} to {to}"),
            Self::Select {
                role,
                provider,
                model,
                source,
                known_model,
            } => {
                write!(f, "  select {provider}/{model} for {role} ({source}")?;
                if !*known_model {
                    f.write_str(", model not in catalog")?;
                }
                f.write_str(")")
            }
        }
    }
}

/// Every step the resolver took, in order.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Trace {
    steps: Vec<TraceStep>,
}

impl Trace {
    /// Returns the steps in the order they were taken.
    #[must_use]
    pub fn steps(&self) -> &[TraceStep] {
        &self.steps
    }

    /// Returns the providers skipped while resolving, with their reasons.
    pub fn skipped(&self) -> impl Iterator<Item = (&RoleId, &ProviderId, &SkipReason)> {
        self.steps.iter().filter_map(|step| match step {
            TraceStep::Skip {
                role,
                provider,
                reason,
            } => Some((role, provider, reason)),
            _ => None,
        })
    }

    /// Returns why a data policy ruled out models while resolving, each reason
    /// once, in the order found. A substitute may still have served the role.
    #[must_use]
    pub fn data_policy_reasons(&self) -> Vec<&SkipReason> {
        let mut reasons = Vec::new();
        for step in &self.steps {
            if let TraceStep::Skip { reason, .. } | TraceStep::Substitute { reason, .. } = step
                && reason.is_data_policy()
                && !reasons.contains(&reason)
            {
                reasons.push(reason);
            }
        }
        reasons
    }

    fn push(&mut self, step: TraceStep) {
        self.steps.push(step);
    }
}

/// One step per line, for `--explain` output and error reports.
impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, step) in self.steps.iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            write!(f, "{step}")?;
        }
        Ok(())
    }
}

/// How a role resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resolution {
    /// The role that was asked for.
    pub role: RoleId,
    /// The role whose preference or override was used. It differs from
    /// `role` when the resolver followed the fallback chain.
    pub served_by: RoleId,
    /// The provider to call.
    pub provider: ProviderId,
    /// The model to ask for.
    pub model: ModelId,
    /// The effort and parameters to send.
    pub settings: Settings,
    /// How the resolver got here.
    pub trace: Trace,
}

impl Resolution {
    /// The same choice, for a host that resolved the role again after `error`,
    /// with more providers available. Its trace starts with the steps of the
    /// resolution that failed, so it also says why no provider could serve the
    /// role then (#1458).
    #[must_use]
    pub fn after(mut self, error: &ResolveError) -> Self {
        let mut trace = error.trace().clone();
        // The error of a rejected pin has the reason, and its trace does not.
        if let ResolveError::OverrideRejected {
            role,
            provider,
            reason,
            ..
        } = error
        {
            trace.push(TraceStep::Skip {
                role: role.clone(),
                provider: provider.clone(),
                reason: reason.clone(),
            });
        }
        trace.steps.append(&mut self.trace.steps);
        self.trace = trace;
        self
    }
}

/// Why a role could not be resolved. Every variant carries the trace up to
/// the failure. The message is one line, whatever the names in it hold,
/// because a checkout's configuration can supply them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    /// A role, or a fallback named by one, is not defined.
    #[error("{}", unknown_role(role, referenced_by.as_ref()))]
    UnknownRole {
        /// The undefined role.
        role: RoleId,
        /// The role whose fallback names it, if any.
        referenced_by: Option<RoleId>,
        /// The steps taken before the failure.
        trace: Trace,
    },
    /// The fallback chain returns to a role already tried.
    #[error(
        "fallback cycle: {}",
        Escaped::line(cycle.iter().map(RoleId::as_str).collect::<Vec<_>>().join(" -> "))
    )]
    FallbackCycle {
        /// The roles in the cycle, starting and ending with the repeated one.
        cycle: Vec<RoleId>,
        /// The steps taken before the failure.
        trace: Trace,
    },
    /// A session override pins a role to a provider and model that cannot
    /// serve it.
    #[error(
        "session override for role `{}` on {} cannot serve it: {}",
        Escaped::line(role),
        Escaped::line(provider),
        Escaped::line(reason)
    )]
    OverrideRejected {
        /// The pinned role.
        role: RoleId,
        /// The pinned provider. The trace's override step names the model.
        provider: ProviderId,
        /// Why the pin cannot be used.
        reason: SkipReason,
        /// The steps taken before the failure.
        trace: Trace,
    },
    /// No provider could serve the role or any role in its fallback chain.
    /// The message gives each reason that comes from a data policy.
    #[error(
        "no provider can serve role `{}` or its fallbacks{}",
        Escaped::line(role),
        Escaped::line(policy_reasons(trace))
    )]
    Unresolved {
        /// The role that was asked for.
        role: RoleId,
        /// Every provider tried and why it was skipped.
        trace: Trace,
    },
}

impl ResolveError {
    /// Returns the steps the resolver took before it failed.
    #[must_use]
    pub fn trace(&self) -> &Trace {
        match self {
            Self::UnknownRole { trace, .. }
            | Self::FallbackCycle { trace, .. }
            | Self::OverrideRejected { trace, .. }
            | Self::Unresolved { trace, .. } => trace,
        }
    }
}

/// The data policy reasons of `trace`, to end the message of an error with.
fn policy_reasons(trace: &Trace) -> String {
    let reasons = trace.data_policy_reasons();
    if reasons.is_empty() {
        return String::new();
    }
    let reasons: Vec<_> = reasons.iter().map(ToString::to_string).collect();
    format!(": {}", reasons.join("; "))
}

fn unknown_role(role: &RoleId, referenced_by: Option<&RoleId>) -> String {
    let role = Escaped::line(role);
    match referenced_by.map(Escaped::line) {
        Some(by) => format!("role `{role}`, the fallback of `{by}`, is not defined"),
        None => format!("role `{role}` is not defined"),
    }
}

fn join(providers: &[ProviderId]) -> String {
    providers
        .iter()
        .map(ProviderId::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolves roles against one set of inputs.
///
/// ```
/// use std::collections::{BTreeMap, BTreeSet};
/// use verona_roles::resolve::{ModelInfo, Resolver, ResolverInput};
/// use verona_types::ProviderId;
///
/// // A role nobody wrote code for, defined entirely in data.
/// let input: ResolverInput = toml::from_str(r#"
///     [roles.reviewer]
///     description = "Reviews a diff."
///     requirements = { tools = true }
///
///     [providers.acme.roles.reviewer]
///     model = "acme-large"
///     effort = "high"
///
///     [priority]
///     global = ["acme"]
/// "#).unwrap();
///
/// let available = BTreeSet::from([ProviderId::from("acme")]);
/// let catalog = BTreeMap::from([(
///     ("acme".into(), "acme-large".into()),
///     ModelInfo { tools: true, ..ModelInfo::default() },
/// )]);
///
/// let resolution = Resolver::new(&input, &available, &catalog)
///     .resolve(&"reviewer".into())
///     .unwrap();
/// assert_eq!(resolution.provider.as_str(), "acme");
/// assert_eq!(resolution.model.as_str(), "acme-large");
/// ```
pub struct Resolver<'a> {
    input: &'a ResolverInput,
    availability: &'a dyn ProviderAvailability,
    catalog: &'a dyn ModelCatalog,
}

impl fmt::Debug for Resolver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resolver")
            .field("input", self.input)
            .finish_non_exhaustive()
    }
}

/// A provider and model that passed every check.
struct Choice<'a> {
    provider: &'a ProviderId,
    /// The model's id, also when the preference or the override has an alias.
    model: ModelId,
    source: PreferenceSource,
    known_model: bool,
    preference: Option<&'a RolePreference>,
    session: Option<&'a SessionOverride>,
}

impl<'a> Resolver<'a> {
    /// Creates a resolver over merged inputs, an availability check and a
    /// model catalog.
    #[must_use]
    pub fn new(
        input: &'a ResolverInput,
        availability: &'a dyn ProviderAvailability,
        catalog: &'a dyn ModelCatalog,
    ) -> Self {
        Self {
            input,
            availability,
            catalog,
        }
    }

    /// Decides which provider, model and settings serve `role`, and records
    /// why.
    ///
    /// # Errors
    ///
    /// Returns a [`ResolveError`], carrying the trace so far, when the role or
    /// a fallback it names is undefined, when the fallback chain loops, when
    /// a session override cannot serve its role, or when no provider can
    /// serve the role or any of its fallbacks.
    pub fn resolve(&self, role: &RoleId) -> Result<Resolution, ResolveError> {
        let mut trace = Trace::default();
        let mut visited: Vec<&RoleId> = Vec::new();
        let mut role_params: Vec<&Params> = Vec::new();
        let mut requirements = RoleRequirements::default();
        let mut current = role;
        let mut referenced_by: Option<&RoleId> = None;

        loop {
            if let Some(start) = visited.iter().position(|seen| *seen == current) {
                let mut cycle: Vec<RoleId> = visited[start..].iter().map(|&r| r.clone()).collect();
                cycle.push(current.clone());
                return Err(ResolveError::FallbackCycle { cycle, trace });
            }
            let Some(def) = self.input.roles.get(current) else {
                return Err(ResolveError::UnknownRole {
                    role: current.clone(),
                    referenced_by: referenced_by.cloned(),
                    trace,
                });
            };
            visited.push(current);
            role_params.push(&def.params);
            requirements = requirements.union(&def.requirements);

            let (order, priority) = self.input.priority.for_role(current);
            let providers = dedup(order);
            trace.push(TraceStep::Role {
                role: current.clone(),
                kind: def.kind,
                requirements,
                providers: providers.iter().map(|&p| p.clone()).collect(),
                priority,
            });

            if let Some(session) = self.input.overrides.get(current) {
                return match self.pinned(current, def.kind, &requirements, session, &mut trace) {
                    Ok(choice) => Ok(finish(role, current, &choice, &role_params, trace)),
                    Err(reason) => Err(ResolveError::OverrideRejected {
                        role: current.clone(),
                        provider: session.provider.clone(),
                        reason,
                        trace,
                    }),
                };
            }

            if let Some(choice) =
                self.first_provider(current, def.kind, &requirements, &providers, &mut trace)
            {
                return Ok(finish(role, current, &choice, &role_params, trace));
            }

            let Some(next) = &def.fallback else {
                return Err(ResolveError::Unresolved {
                    role: role.clone(),
                    trace,
                });
            };
            trace.push(TraceStep::Fallback {
                from: current.clone(),
                to: next.clone(),
            });
            referenced_by = Some(current);
            current = next;
        }
    }

    /// Checks a session override for `role`.
    fn pinned(
        &self,
        role: &RoleId,
        kind: ModelKind,
        requirements: &RoleRequirements,
        session: &'a SessionOverride,
        trace: &mut Trace,
    ) -> Result<Choice<'a>, SkipReason> {
        trace.push(TraceStep::Override {
            role: role.clone(),
            provider: session.provider.clone(),
            model: session.model.clone(),
        });
        self.availability_of(&session.provider)?;
        let (model, known_model) =
            self.check(&session.provider, &session.model, kind, requirements)?;
        // The provider's own tuning still applies when it names the same model.
        let preference = self
            .preference(&session.provider, role)
            .map(|(pref, _)| pref)
            .filter(|pref| self.id_of(&session.provider, &pref.model) == model);
        Ok(Choice {
            provider: &session.provider,
            model,
            source: PreferenceSource::SessionOverride,
            known_model,
            preference,
            session: Some(session),
        })
    }

    /// Tries `providers` in order for `role`, recording each one skipped.
    fn first_provider(
        &self,
        role: &RoleId,
        kind: ModelKind,
        requirements: &RoleRequirements,
        providers: &[&'a ProviderId],
        trace: &mut Trace,
    ) -> Option<Choice<'a>> {
        for &provider in providers {
            let outcome = self.availability_of(provider).and_then(|()| {
                let (preference, source) = self
                    .preference(provider, role)
                    .ok_or(SkipReason::NoPreference)?;
                let mut checked = self.check(provider, &preference.model, kind, requirements);
                if let Err(reason) = &checked
                    && reason.is_data_policy()
                    && let Some(substitute) = &preference.policy_substitute
                {
                    trace.push(TraceStep::Substitute {
                        role: role.clone(),
                        provider: provider.clone(),
                        model: substitute.clone(),
                        reason: reason.clone(),
                    });
                    checked = self.check(provider, substitute, kind, requirements);
                }
                let (model, known_model) = checked?;
                Ok(Choice {
                    provider,
                    model,
                    source,
                    known_model,
                    preference: Some(preference),
                    session: None,
                })
            });
            match outcome {
                Ok(choice) => return Some(choice),
                Err(reason) => trace.push(TraceStep::Skip {
                    role: role.clone(),
                    provider: provider.clone(),
                    reason,
                }),
            }
        }
        None
    }

    fn preference(
        &self,
        provider: &ProviderId,
        role: &RoleId,
    ) -> Option<(&'a RolePreference, PreferenceSource)> {
        self.input.providers.get(provider)?.for_role(role)
    }

    fn availability_of(&self, provider: &ProviderId) -> Result<(), SkipReason> {
        match self.availability.availability(provider) {
            Availability::Available => Ok(()),
            Availability::Unavailable { reason } => Err(SkipReason::Unavailable { detail: reason }),
        }
    }

    /// The id to send for the model that a preference or an override names. A
    /// name that the catalog does not know can still be an id.
    fn id_of(&self, provider: &ProviderId, name: &ModelId) -> ModelId {
        self.catalog
            .model_id(provider, name)
            .unwrap_or_else(|| name.clone())
    }

    /// Checks a provider's model against the provider's data policy and a
    /// role. Returns the model's id and whether the catalog knows the model.
    /// Every check is about that id, because the request goes out with it.
    ///
    /// The policy is the reason for a model that is known to break it, even if
    /// the catalog lacks the model. For a model without a record, any other
    /// reason comes first, because a misspelled id has no record either.
    fn check(
        &self,
        provider: &ProviderId,
        name: &ModelId,
        kind: ModelKind,
        requirements: &RoleRequirements,
    ) -> Result<(ModelId, bool), SkipReason> {
        let model = &self.id_of(provider, name);
        if let Availability::Unavailable { reason } =
            self.availability.model_availability(provider, model, kind)
        {
            return Err(SkipReason::Unavailable { detail: reason });
        }
        let fits = match self.catalog.model_info(provider, model) {
            None if requirements.is_empty() => Ok(false),
            None => Err(SkipReason::UnknownModel {
                model: model.clone(),
            }),
            Some(info) => {
                let unmet = info.unmet(kind, requirements);
                if unmet.is_empty() {
                    Ok(true)
                } else {
                    Err(SkipReason::RequirementsUnmet {
                        model: model.clone(),
                        unmet,
                    })
                }
            }
        };
        let known = match self.ruled_out(provider, model) {
            Some(conflict) if conflict.needs.is_some() || fits.is_ok() => {
                return Err(SkipReason::DataRetention(Box::new(conflict)));
            }
            Some(_) | None => fits?,
        };
        Ok((model.clone(), known))
    }

    /// Why the data policy of `provider` rules out `model`, if it does.
    fn ruled_out(&self, provider: &ProviderId, model: &ModelId) -> Option<RetentionConflict> {
        let policy = &self.input.providers.get(provider)?.data_policy;
        let needs = self.catalog.data_retention(provider, model);
        (!policy.allows_retention(model, needs)).then(|| RetentionConflict {
            provider: provider.clone(),
            model: model.clone(),
            needs,
        })
    }
}

/// Records the choice and builds the resolution with layered settings.
fn finish(
    requested: &RoleId,
    served_by: &RoleId,
    choice: &Choice<'_>,
    role_params: &[&Params],
    mut trace: Trace,
) -> Resolution {
    trace.push(TraceStep::Select {
        role: served_by.clone(),
        provider: choice.provider.clone(),
        model: choice.model.clone(),
        source: choice.source,
        known_model: choice.known_model,
    });

    // Lowest precedence first: the last fallback's defaults, up to the
    // requested role's, then the preference, then the session override.
    let mut params = Params::new();
    for layer in role_params.iter().rev() {
        params.extend(layer.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut effort = None;
    if let Some(preference) = choice.preference {
        params.extend(preference.params.clone());
        effort = preference.effort;
    }
    if let Some(session) = choice.session {
        params.extend(session.params.clone());
        effort = session.effort.or(effort);
    }

    Resolution {
        role: requested.clone(),
        served_by: served_by.clone(),
        provider: choice.provider.clone(),
        model: choice.model.clone(),
        settings: Settings { effort, params },
        trace,
    }
}

/// Drops repeated providers, keeping each at its first position.
fn dedup(order: &[ProviderId]) -> Vec<&ProviderId> {
    let mut seen = BTreeSet::new();
    order.iter().filter(|p| seen.insert(*p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::ParamValue;
    use verona_types::ReasoningEffort;

    /// A catalog with a large and a small model on two providers.
    ///
    /// - `anthropic/big`: tools, vision, reasoning, 200k context.
    /// - `anthropic/small`: tools, 100k context.
    /// - `openai/big`: tools, vision, reasoning, 400k context.
    /// - `openai/small`: tools, vision, 32k context.
    /// - `acme/judge`: a decision model.
    fn catalog() -> BTreeMap<(ProviderId, ModelId), ModelInfo> {
        let llm = |tools, vision, reasoning, context| ModelInfo {
            kind: ModelKind::Llm,
            tools,
            vision,
            reasoning,
            context_window: Some(BilledTokens::new(context)),
        };
        BTreeMap::from([
            (
                ("anthropic".into(), "big".into()),
                llm(true, true, true, 200_000),
            ),
            (
                ("anthropic".into(), "small".into()),
                llm(true, false, false, 100_000),
            ),
            (
                ("openai".into(), "big".into()),
                llm(true, true, true, 400_000),
            ),
            (
                ("openai".into(), "small".into()),
                llm(true, true, false, 32_000),
            ),
            (
                ("acme".into(), "judge".into()),
                ModelInfo {
                    kind: ModelKind::Decision,
                    ..ModelInfo::default()
                },
            ),
        ])
    }

    fn all_available() -> BTreeSet<ProviderId> {
        BTreeSet::from(["anthropic".into(), "openai".into(), "acme".into()])
    }

    /// Roles `main`, `utility` and `summarizer`, chained by fallback, with
    /// both providers serving `main` and `utility` only.
    fn input(extra: &str) -> ResolverInput {
        let base = r#"
            [roles.main]
            description = "Drives the session."
            requirements = { tools = true, reasoning = true }
            params = { max_output_tokens = 32000 }

            [roles.utility]
            description = "Small jobs."
            fallback = "main"
            params = { max_output_tokens = 4096, temperature = 0.0 }

            [roles.summarizer]
            description = "Summarizes text."
            fallback = "utility"
            requirements = { min_context = 150000 }
            params = { max_output_tokens = 2048 }

            [providers.anthropic.roles.main]
            model = "big"
            effort = "high"
            params = { temperature = 1.0 }

            [providers.anthropic.roles.utility]
            model = "small"
            effort = "low"

            [providers.openai.roles.main]
            model = "big"
            effort = "medium"

            [providers.openai.roles.utility]
            model = "small"
        "#;
        let mut input: ResolverInput =
            toml::from_str(&format!("{base}\n{extra}")).expect("input parses");
        if input.priority.global.is_empty() {
            input.priority.global = vec!["anthropic".into(), "openai".into()];
        }
        input
    }

    /// [`catalog`] with a record that `anthropic/big` needs 30 days of data
    /// retention and `anthropic/small` none. `anthropic/hidden` needs 30 days
    /// too, but is not in the catalog.
    struct Recorded(BTreeMap<(ProviderId, ModelId), ModelInfo>);

    impl ModelCatalog for Recorded {
        fn model_info(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelInfo> {
            self.0
                .model_info(provider, &self.model_id(provider, model)?)
        }

        /// `large` and `tiny` are aliases of `anthropic/big` and
        /// `anthropic/small`.
        fn model_id(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelId> {
            let id = match (provider.as_str(), model.as_str()) {
                ("anthropic", "large") => "big",
                ("anthropic", "tiny") => "small",
                (_, id) => id,
            };
            self.0.model_id(provider, &id.into())
        }

        fn data_retention(&self, provider: &ProviderId, model: &ModelId) -> Option<Duration> {
            match (provider.as_str(), model.as_str()) {
                ("anthropic", "big" | "hidden") => Some(Duration::from_hours(720)),
                ("anthropic", "small") => Some(Duration::ZERO),
                _ => None,
            }
        }
    }

    fn resolve_with(
        input: &ResolverInput,
        available: &BTreeSet<ProviderId>,
        role: &str,
    ) -> Result<Resolution, ResolveError> {
        Resolver::new(input, available, &Recorded(catalog())).resolve(&role.into())
    }

    fn resolve(input: &ResolverInput, role: &str) -> Result<Resolution, ResolveError> {
        resolve_with(input, &all_available(), role)
    }

    fn fallbacks(trace: &Trace) -> Vec<(&str, &str)> {
        trace
            .steps()
            .iter()
            .filter_map(|step| match step {
                TraceStep::Fallback { from, to } => Some((from.as_str(), to.as_str())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn user_defined_role_resolves_from_data_alone() {
        let input = input(
            r#"
            [roles.reviewer]
            description = "Reviews a diff."
            requirements = { tools = true, vision = true }

            [providers.openai.roles.reviewer]
            model = "big"
            effort = "xhigh"
            "#,
        );
        let res = resolve(&input, "reviewer").expect("resolves");
        assert_eq!(res.role, RoleId::from("reviewer"));
        assert_eq!(res.served_by, RoleId::from("reviewer"));
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "big")
        );
        assert_eq!(res.settings.effort, Some(ReasoningEffort::Xhigh));
        // Anthropic is first in priority but has no preference for the role.
        assert_eq!(
            res.trace.skipped().collect::<Vec<_>>(),
            [(
                &RoleId::from("reviewer"),
                &ProviderId::from("anthropic"),
                &SkipReason::NoPreference
            )]
        );
    }

    #[test]
    fn first_provider_in_priority_serves_the_role() {
        let res = resolve(&input(""), "main").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("anthropic", "big")
        );
        assert_eq!(res.settings.effort, Some(ReasoningEffort::High));
        assert_eq!(res.trace.skipped().count(), 0);
        assert!(matches!(
            res.trace.steps().last(),
            Some(TraceStep::Select {
                source: PreferenceSource::Role,
                known_model: true,
                ..
            })
        ));
    }

    #[test]
    fn unavailable_provider_is_skipped() {
        let available = BTreeSet::from([ProviderId::from("openai")]);
        let res = resolve_with(&input(""), &available, "main").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "big")
        );
        assert_eq!(res.settings.effort, Some(ReasoningEffort::Medium));
        assert_eq!(
            res.trace.skipped().collect::<Vec<_>>(),
            [(
                &RoleId::from("main"),
                &ProviderId::from("anthropic"),
                &SkipReason::Unavailable {
                    detail: "no credentials".into()
                }
            )]
        );
    }

    #[test]
    fn requirement_mismatch_appears_in_the_trace() {
        let input = input(
            r#"
            [roles.describer]
            description = "Describes screenshots."
            requirements = { vision = true, min_context = 120000 }

            [providers.anthropic.roles.describer]
            model = "small"

            [providers.openai.roles.describer]
            model = "big"
            "#,
        );
        let res = resolve(&input, "describer").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "big")
        );
        assert_eq!(
            res.trace.skipped().collect::<Vec<_>>(),
            [(
                &RoleId::from("describer"),
                &ProviderId::from("anthropic"),
                &SkipReason::RequirementsUnmet {
                    model: "small".into(),
                    unmet: vec![
                        Unmet::Vision,
                        Unmet::Context {
                            required: BilledTokens::new(120_000),
                            found: Some(BilledTokens::new(100_000))
                        }
                    ],
                }
            )]
        );
        let text = res.trace.to_string();
        assert!(
            text.contains("skip anthropic: small has no image input"),
            "{text}"
        );
        assert!(text.contains("select openai/big for describer"), "{text}");
    }

    #[test]
    fn context_windows_serialize_as_bare_numbers() {
        let info = catalog()[&("openai".into(), "small".into())];
        let text = "kind = \"llm\"\ntools = true\nvision = true\nreasoning = false\n\
                    context_window = 32000\n";
        assert_eq!(toml::to_string(&info).expect("serializes"), text);
        assert_eq!(toml::from_str::<ModelInfo>(text).expect("parses"), info);

        let requirements = RoleRequirements {
            min_context: Some(BilledTokens::new(150_000)),
            ..RoleRequirements::default()
        };
        let text = "tools = false\nvision = false\nreasoning = false\nmin_context = 150000\n";
        assert_eq!(toml::to_string(&requirements).expect("serializes"), text);

        let [unmet] = info.unmet(ModelKind::Llm, &requirements)[..] else {
            panic!("only the context falls short");
        };
        let text = "requirement = \"context\"\nrequired = 150000\nfound = 32000\n";
        assert_eq!(toml::to_string(&unmet).expect("serializes"), text);
        assert_eq!(toml::from_str::<Unmet>(text).expect("parses"), unmet);
    }

    #[test]
    fn wrong_kind_of_model_is_a_requirement_mismatch() {
        let input = input(
            r#"
            [roles.judge]
            description = "Answers yes or no."
            kind = "decision"

            [providers.anthropic.roles.judge]
            model = "small"

            [providers.acme.roles.judge]
            model = "judge"

            [priority.roles]
            judge = ["anthropic", "acme"]
            "#,
        );
        let res = resolve(&input, "judge").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("acme", "judge")
        );
        assert_eq!(
            res.trace.skipped().next().map(|(_, _, reason)| reason),
            Some(&SkipReason::RequirementsUnmet {
                model: "small".into(),
                unmet: vec![Unmet::Kind {
                    required: ModelKind::Decision,
                    found: ModelKind::Llm
                }],
            })
        );
        assert!(matches!(
            res.trace.steps().first(),
            Some(TraceStep::Role {
                priority: PrioritySource::Role,
                ..
            })
        ));
    }

    #[test]
    fn fallback_chain_is_followed_in_order() {
        // Nobody serves `summarizer`; `utility`'s models are too small for its
        // context requirement, so the chain ends at `main`.
        let res = resolve(&input(""), "summarizer").expect("resolves");
        assert_eq!(res.role, RoleId::from("summarizer"));
        assert_eq!(res.served_by, RoleId::from("main"));
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("anthropic", "big")
        );
        assert_eq!(
            fallbacks(&res.trace),
            [("summarizer", "utility"), ("utility", "main")]
        );
        let skipped: Vec<_> = res
            .trace
            .skipped()
            .map(|(role, provider, _)| (role.as_str(), provider.as_str()))
            .collect();
        assert_eq!(
            skipped,
            [
                ("summarizer", "anthropic"),
                ("summarizer", "openai"),
                ("utility", "anthropic"),
                ("utility", "openai"),
            ]
        );
    }

    #[test]
    fn fallback_stops_at_the_first_role_that_resolves() {
        let input = input(
            r#"
            [roles.title]
            description = "Names the session."
            fallback = "utility"
            "#,
        );
        let res = resolve(&input, "title").expect("resolves");
        assert_eq!(res.served_by, RoleId::from("utility"));
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("anthropic", "small")
        );
        assert_eq!(fallbacks(&res.trace), [("title", "utility")]);
    }

    #[test]
    fn requirements_carry_down_the_fallback_chain() {
        // `vision-utility` needs vision. Its fallback `utility` asks for
        // nothing, but Anthropic's utility model has no vision, so OpenAI's
        // serves it.
        let input = input(
            r#"
            [roles.vision-utility]
            description = "Small jobs on images."
            fallback = "utility"
            requirements = { vision = true }
            "#,
        );
        let res = resolve(&input, "vision-utility").expect("resolves");
        assert_eq!(res.served_by, RoleId::from("utility"));
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "small")
        );

        // Asked for directly, `utility` goes to Anthropic.
        let direct = resolve(&input, "utility").expect("resolves");
        assert_eq!(direct.provider.as_str(), "anthropic");
    }

    #[test]
    fn fallback_cycle_is_detected() {
        let input = input(
            r#"
            [roles.a]
            description = "A."
            fallback = "b"

            [roles.b]
            description = "B."
            fallback = "c"

            [roles.c]
            description = "C."
            fallback = "b"
            "#,
        );
        let err = resolve(&input, "a").expect_err("cycle");
        let ResolveError::FallbackCycle { cycle, trace } = &err else {
            panic!("expected a cycle, got {err:?}");
        };
        assert_eq!(cycle, &[RoleId::from("b"), "c".into(), "b".into()]);
        assert_eq!(fallbacks(trace), [("a", "b"), ("b", "c"), ("c", "b")]);
        assert_eq!(err.to_string(), "fallback cycle: b -> c -> b");
    }

    /// A checkout's configuration can name a role, a provider or a model.
    #[test]
    fn a_line_break_in_a_name_cannot_add_a_line_to_an_error() {
        for (settings, expected) in [
            (
                "[roles.NAME]\ndescription = ''\nfallback = NAME",
                r"fallback cycle: a\nb -> a\nb",
            ),
            (
                "[roles.NAME]\ndescription = ''\nfallback = 'none'",
                r"role `none`, the fallback of `a\nb`, is not defined",
            ),
            ("", r"role `a\nb` is not defined"),
            (
                "[roles.NAME]\ndescription = ''",
                r"no provider can serve role `a\nb` or its fallbacks",
            ),
            (
                "[roles.NAME]\ndescription = ''\n\
                 [overrides.NAME]\nprovider = NAME\nmodel = NAME",
                r"session override for role `a\nb` on a\nb cannot serve it: unavailable",
            ),
            (
                "[roles.NAME]\ndescription = ''\nrequirements = { tools = true }\n\
                 [overrides.NAME]\nprovider = 'openai'\nmodel = NAME",
                r"session override for role `a\nb` on openai cannot serve it: a\nb is not in the catalog",
            ),
            (
                "[roles.NAME]\ndescription = ''\n[providers.openai]\n\
                 default = { model = NAME }\ndata_policy = { retention = 'zero' }",
                r"no provider can serve role `a\nb` or its fallbacks: the catalog does not say whether a\nb needs",
            ),
        ] {
            let input = input(&settings.replace("NAME", r#""a\nb""#));
            let message = resolve(&input, "a\nb").expect_err(expected).to_string();
            assert!(message.starts_with(expected), "{message}");
            assert_eq!(message.lines().count(), 1, "{message}");
        }
    }

    #[test]
    fn role_that_falls_back_to_itself_is_a_cycle() {
        let input = input(
            r#"
            [roles.loop]
            description = "Loops."
            fallback = "loop"
            "#,
        );
        let err = resolve(&input, "loop").expect_err("cycle");
        assert!(matches!(
            err,
            ResolveError::FallbackCycle { ref cycle, .. } if cycle.len() == 2
        ));
    }

    #[test]
    fn undefined_roles_are_typed_errors() {
        let input = input(
            r#"
            [roles.orphan]
            description = "Falls back to nothing that exists."
            fallback = "missing"
            "#,
        );
        let err = resolve(&input, "nope").expect_err("unknown");
        assert_eq!(
            err,
            ResolveError::UnknownRole {
                role: "nope".into(),
                referenced_by: None,
                trace: Trace::default(),
            }
        );

        let err = resolve(&input, "orphan").expect_err("unknown fallback");
        assert!(matches!(
            &err,
            ResolveError::UnknownRole { role, referenced_by: Some(by), .. }
                if role.as_str() == "missing" && by.as_str() == "orphan"
        ));
        assert_eq!(fallbacks(err.trace()), [("orphan", "missing")]);
        assert_eq!(
            err.to_string(),
            "role `missing`, the fallback of `orphan`, is not defined"
        );
    }

    #[test]
    fn unresolved_role_carries_every_skip() {
        let err = resolve_with(&input(""), &BTreeSet::new(), "summarizer").expect_err("none");
        let ResolveError::Unresolved { role, trace } = &err else {
            panic!("expected unresolved, got {err:?}");
        };
        assert_eq!(role.as_str(), "summarizer");
        assert_eq!(trace.skipped().count(), 6);
        assert!(
            trace
                .skipped()
                .all(|(_, _, reason)| matches!(reason, SkipReason::Unavailable { .. }))
        );
    }

    #[test]
    fn provider_default_serves_unlisted_roles() {
        let input = input(
            r#"
            [roles.classifier]
            description = "Labels things."

            [providers.openai.default]
            model = "small"
            effort = "minimal"

            [priority]
            global = ["openai", "anthropic"]
            "#,
        );
        let res = resolve(&input, "classifier").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "small")
        );
        assert_eq!(res.settings.effort, Some(ReasoningEffort::Minimal));
        assert!(matches!(
            res.trace.steps().last(),
            Some(TraceStep::Select {
                source: PreferenceSource::ProviderDefault,
                ..
            })
        ));
        // A role the provider names still uses its own preference.
        let main = resolve(&input, "main").expect("resolves");
        assert_eq!(main.settings.effort, Some(ReasoningEffort::Medium));
    }

    #[test]
    fn unknown_model_serves_only_roles_without_requirements() {
        let input = input(
            r#"
            [roles.chat]
            description = "Chats."

            [roles.coder]
            description = "Writes code."
            requirements = { tools = true }

            [providers.anthropic.roles.chat]
            model = "brand-new"

            [providers.anthropic.roles.coder]
            model = "brand-new"

            [providers.openai.roles.coder]
            model = "big"
            "#,
        );
        let chat = resolve(&input, "chat").expect("resolves");
        assert_eq!(chat.model.as_str(), "brand-new");
        assert!(matches!(
            chat.trace.steps().last(),
            Some(TraceStep::Select {
                known_model: false,
                ..
            })
        ));

        let coder = resolve(&input, "coder").expect("resolves");
        assert_eq!(coder.provider.as_str(), "openai");
        assert_eq!(
            coder.trace.skipped().next().map(|(_, _, reason)| reason),
            Some(&SkipReason::UnknownModel {
                model: "brand-new".into()
            })
        );
    }

    #[test]
    fn settings_layer_role_defaults_preference_and_override() {
        // `summarizer` resolves through `utility` to `main`: the requested
        // role's defaults win over its fallbacks', and the preference's
        // parameters win over every role default.
        let res = resolve(&input(""), "summarizer").expect("resolves");
        assert_eq!(res.settings.effort, Some(ReasoningEffort::High));
        assert_eq!(
            res.settings.params,
            Params::from([
                ("max_output_tokens".into(), ParamValue::Integer(2048)),
                ("temperature".into(), ParamValue::Float(1.0)),
            ])
        );
    }

    #[test]
    fn session_override_pins_a_role() {
        let input = input(
            r#"
            [overrides.main]
            provider = "openai"
            model = "big"
            params = { max_output_tokens = 64000 }
            "#,
        );
        let res = resolve(&input, "main").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "big")
        );
        // OpenAI's own preference names the same model, so its effort holds.
        assert_eq!(res.settings.effort, Some(ReasoningEffort::Medium));
        assert_eq!(
            res.settings.params["max_output_tokens"],
            ParamValue::Integer(64000)
        );
        assert!(matches!(
            res.trace.steps().last(),
            Some(TraceStep::Select {
                source: PreferenceSource::SessionOverride,
                ..
            })
        ));

        // Roles that fall back to `main` follow the pin too.
        let utility = resolve_with(&input, &BTreeSet::from(["openai".into()]), "summarizer")
            .expect("resolves");
        assert_eq!(utility.served_by.as_str(), "main");
        assert_eq!(utility.provider.as_str(), "openai");
    }

    #[test]
    fn session_override_effort_replaces_preference_effort() {
        let input = input(
            r#"
            [overrides.main]
            provider = "anthropic"
            model = "big"
            effort = "max"
            "#,
        );
        let res = resolve(&input, "main").expect("resolves");
        assert_eq!(res.settings.effort, Some(ReasoningEffort::Max));
        assert_eq!(res.settings.params["temperature"], ParamValue::Float(1.0));
    }

    #[test]
    fn session_override_that_cannot_serve_is_an_error() {
        let input = input(
            r#"
            [overrides.main]
            provider = "openai"
            model = "small"
            "#,
        );
        let err = resolve(&input, "main").expect_err("small has no reasoning");
        assert!(matches!(
            &err,
            ResolveError::OverrideRejected {
                reason: SkipReason::RequirementsUnmet { .. },
                ..
            }
        ));
        assert_eq!(
            err.to_string(),
            "session override for role `main` on openai cannot serve it: small has no extended reasoning"
        );

        let available = BTreeSet::from([ProviderId::from("anthropic")]);
        let err = resolve_with(&input, &available, "main").expect_err("openai unavailable");
        assert!(matches!(
            err,
            ResolveError::OverrideRejected {
                reason: SkipReason::Unavailable { .. },
                ..
            }
        ));
    }

    #[test]
    fn a_choice_after_a_failed_resolution_says_first_why_that_one_failed() {
        let pin = "[overrides.main]\nprovider = 'openai'\nmodel = 'big'";
        let role =
            "role main (llm, requires tools, reasoning): try [anthropic, openai] (global priority)";
        let pinned = "  session override pins main to openai/big";
        for (extra, expected) in [
            (
                "",
                &[
                    role,
                    "  skip anthropic: unavailable (no credentials)",
                    "  skip openai: unavailable (no credentials)",
                    role,
                    "  skip anthropic: unavailable (no credentials)",
                    "  select openai/big for main (role preference)",
                ][..],
            ),
            (
                pin,
                &[
                    role,
                    pinned,
                    "  skip openai: unavailable (no credentials)",
                    role,
                    pinned,
                    "  select openai/big for main (session override)",
                ],
            ),
        ] {
            let input = input(extra);
            let error = resolve_with(&input, &BTreeSet::new(), "main").expect_err("no provider");
            let openai = BTreeSet::from([ProviderId::from("openai")]);
            let choice = resolve_with(&input, &openai, "main").expect("openai serves it");
            let after = choice.clone().after(&error);
            assert_eq!(after.trace.to_string(), expected.join("\n"));
            let trace = after.trace.clone();
            assert_eq!(after, Resolution { trace, ..choice });
        }
    }

    /// What [`SkipReason::DataRetention`] says about a model of `provider`.
    fn retention_reason(provider: &str, model: &str, needs: Option<Duration>) -> SkipReason {
        SkipReason::DataRetention(Box::new(RetentionConflict {
            provider: provider.into(),
            model: model.into(),
            needs,
        }))
    }

    const DAYS_30: Option<Duration> = Some(Duration::from_hours(720));
    const ZERO: &str = "[providers.anthropic.data_policy]\nretention = 'zero'\n";

    #[test]
    fn a_policy_skips_a_model_that_needs_retention_and_says_why() {
        let res = resolve(&input(ZERO), "main").expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("openai", "big")
        );
        let reason = retention_reason("anthropic", "big", DAYS_30);
        assert_eq!(
            res.trace.skipped().collect::<Vec<_>>(),
            [(
                &RoleId::from("main"),
                &ProviderId::from("anthropic"),
                &reason
            )]
        );
        assert_eq!(res.trace.data_policy_reasons(), [&reason]);
        assert_eq!(
            reason.to_string(),
            "big needs 30-day data retention, which providers.anthropic.data_policy.retention = \
             \"zero\" rules out unless providers.anthropic.data_policy.zero_retention_models \
             lists the model"
        );
        // A model that needs none still serves its role.
        let utility = resolve(&input(ZERO), "utility").expect("resolves");
        assert_eq!(utility.model.as_str(), "small");
        assert_eq!(utility.provider.as_str(), "anthropic");
        assert_eq!(
            utility.trace.data_policy_reasons(),
            Vec::<&SkipReason>::new()
        );
    }

    #[test]
    fn without_a_policy_retention_does_not_matter() {
        for extra in [
            "",
            "[providers.anthropic.data_policy]\nretention = 'standard'\n",
        ] {
            let res = resolve(&input(extra), "main").expect("resolves");
            assert_eq!(res.provider.as_str(), "anthropic");
            assert_eq!(res.trace, resolve(&input(""), "main").expect("main").trace);
        }
    }

    #[test]
    fn an_approved_model_serves_its_role_under_the_policy() {
        let approved = format!("{ZERO}zero_retention_models = ['big']\n");
        let res = resolve(&input(&approved), "main").expect("resolves");
        assert_eq!(res.provider.as_str(), "anthropic");
        assert_eq!(res.trace.data_policy_reasons(), Vec::<&SkipReason>::new());
    }

    #[test]
    fn an_alias_gives_the_id_that_the_provider_knows() {
        // `large` is an alias of `big`, for a preference and for an override.
        let preferred = "[providers.anthropic.roles.main]\nmodel = 'large'\neffort = 'high'\n";
        let named = |text: &str| -> ResolverInput {
            let mut input = input("");
            let extra: ResolverInput = toml::from_str(text).expect("input parses");
            input.overrides = extra.overrides;
            for (provider, prefs) in extra.providers {
                let known = input
                    .providers
                    .get_mut(&provider)
                    .expect("a known provider");
                known.data_policy = prefs.data_policy;
                known.roles.extend(prefs.roles);
            }
            input
        };
        let pin = "[overrides.main]\nprovider = 'anthropic'\nmodel = 'large'\n";
        for text in [preferred, pin, &format!("{preferred}{pin}")] {
            let res = resolve(&named(text), "main").expect("resolves");
            assert_eq!(res.provider.as_str(), "anthropic", "{text}");
            assert_eq!(res.model.as_str(), "big", "{text}");
            // The preference tunes the model by either name.
            assert_eq!(res.settings.effort, Some(ReasoningEffort::High), "{text}");
            assert!(
                matches!(res.trace.steps().last(), Some(TraceStep::Select { model, .. })
                    if model.as_str() == "big"),
                "{text}"
            );
        }

        // The policy is about the model, so its alias neither avoids the rule
        // nor approves the model.
        for policy in [ZERO, &format!("{ZERO}zero_retention_models = ['large']\n")] {
            let error = resolve(&named(&format!("{policy}{pin}")), "main").expect_err("refused");
            let ResolveError::OverrideRejected { reason, .. } = error else {
                panic!("{error:?}");
            };
            assert_eq!(reason, retention_reason("anthropic", "big", DAYS_30));
        }
        let approved = format!("{ZERO}zero_retention_models = ['big']\n{pin}");
        let res = resolve(&named(&approved), "main").expect("resolves");
        assert_eq!(res.model.as_str(), "big");
    }

    #[test]
    fn a_model_without_a_record_is_ruled_out_and_the_reason_says_so() {
        let zero = "[providers.openai.data_policy]\nretention = 'zero'\n";
        let available = BTreeSet::from([ProviderId::from("openai")]);
        let err = resolve_with(&input(zero), &available, "main").expect_err("no record");
        let reason = retention_reason("openai", "big", None);
        assert_eq!(err.trace().data_policy_reasons(), [&reason]);
        assert_eq!(
            reason.to_string(),
            "the catalog does not say whether big needs data retention, so \
             providers.openai.data_policy.retention = \"zero\" rules it out unless \
             providers.openai.data_policy.zero_retention_models lists the model"
        );
        let listed = format!("{zero}zero_retention_models = ['big']\n");
        let res = resolve_with(&input(&listed), &available, "main").expect("resolves");
        assert_eq!(res.provider.as_str(), "openai");
    }

    #[test]
    fn the_policy_is_the_reason_only_where_it_decides() {
        let refused = |model: &str| {
            let pin =
                format!("{ZERO}[overrides.main]\nprovider = 'anthropic'\nmodel = '{model}'\n");
            match resolve(&input(&pin), "main").expect_err("refused") {
                ResolveError::OverrideRejected { reason, .. } => reason,
                other => panic!("expected a rejected override, got {other:?}"),
            }
        };
        // A record counts even for a model that the catalog lacks.
        assert_eq!(
            refused("hidden"),
            retention_reason("anthropic", "hidden", DAYS_30)
        );
        // A misspelled id has no record, but the policy is not what is wrong.
        assert_eq!(
            refused("bgi"),
            SkipReason::UnknownModel {
                model: "bgi".into()
            }
        );
        // Nor is it for a model that fails the role's requirements.
        assert!(matches!(
            refused("small"),
            SkipReason::RequirementsUnmet { .. }
        ));
    }

    #[test]
    fn a_substitute_serves_the_role_when_the_policy_rules_out_the_preferred_model() {
        let with = |substitute: &str, policy: &str| {
            let extra = format!(
                "[roles.draft]\ndescription = 'Drafts.'\nrequirements = {{ tools = true }}\n\
                 [providers.anthropic.roles.draft]\nmodel = 'big'\neffort = 'high'\n\
                 policy_substitute = '{substitute}'\nparams = {{ temperature = 0.5 }}\n{policy}"
            );
            resolve(&input(&extra), "draft")
        };
        let plain = with("small", "").expect("resolves");
        assert_eq!(plain.model.as_str(), "big");

        let res = with("small", ZERO).expect("resolves");
        assert_eq!(
            (res.provider.as_str(), res.model.as_str()),
            ("anthropic", "small")
        );
        assert_eq!(res.settings, plain.settings);
        assert_eq!(res.trace.skipped().count(), 0);
        assert_eq!(
            res.trace.to_string(),
            "role draft (llm, requires tools): try [anthropic, openai] (global priority)\n  \
             try anthropic/small instead: big needs 30-day data retention, which \
             providers.anthropic.data_policy.retention = \"zero\" rules out unless \
             providers.anthropic.data_policy.zero_retention_models lists the model\n  \
             select anthropic/small for draft (role preference)"
        );

        // The substitute must meet the policy too.
        let err = with("hidden", ZERO).expect_err("nothing serves it");
        assert_eq!(
            err.trace().skipped().next().map(|(_, _, reason)| reason),
            Some(&retention_reason("anthropic", "hidden", DAYS_30))
        );
        assert_eq!(
            err.to_string(),
            format!(
                "no provider can serve role `draft` or its fallbacks: {}; {}",
                retention_reason("anthropic", "big", DAYS_30),
                retention_reason("anthropic", "hidden", DAYS_30)
            )
        );
    }

    #[test]
    fn a_substitute_does_not_replace_a_model_that_fails_for_another_reason() {
        let input = input(&format!(
            "[roles.seer]\nrequirements = {{ vision = true }}\n\
             [providers.anthropic.roles.seer]\nmodel = 'small'\npolicy_substitute = 'big'\n\
             {ZERO}"
        ));
        let err = resolve(&input, "seer").expect_err("small has no vision");
        assert!(matches!(
            err.trace().skipped().next(),
            Some((_, _, SkipReason::RequirementsUnmet { .. }))
        ));
    }

    #[test]
    fn same_inputs_give_the_same_resolution() {
        let toml = r#"
            [roles.reviewer]
            description = "Reviews."
            fallback = "main"
            requirements = { vision = true }

            [providers.anthropic.roles.reviewer]
            model = "small"

            [priority]
            global = ["anthropic", "openai", "anthropic"]
        "#;
        let first = resolve(&input(toml), "reviewer").expect("resolves");
        for _ in 0..10 {
            assert_eq!(resolve(&input(toml), "reviewer").expect("resolves"), first);
        }
        // A provider listed twice is tried once.
        assert!(matches!(
            first.trace.steps().first(),
            Some(TraceStep::Role { providers, .. }) if providers.len() == 2
        ));
    }

    #[test]
    fn trace_explains_each_step() {
        let available = BTreeSet::from([ProviderId::from("openai")]);
        let res = resolve_with(&input(""), &available, "summarizer").expect("resolves");
        let text = res.trace.to_string();
        let expected = [
            "role summarizer (llm, requires context >= 150000): try [anthropic, openai] (global priority)",
            "  skip anthropic: unavailable (no credentials)",
            "  skip openai: no preference for this role",
            "fall back from summarizer to utility",
            "role utility (llm, requires context >= 150000): try [anthropic, openai] (global priority)",
            "  skip anthropic: unavailable (no credentials)",
            "  skip openai: small has a 32000-token context, but the role needs 150000",
            "fall back from utility to main",
            "role main (llm, requires tools, reasoning, context >= 150000): try [anthropic, openai] (global priority)",
            "  skip anthropic: unavailable (no credentials)",
            "  select openai/big for main (role preference)",
        ]
        .join("\n");
        assert_eq!(text, expected);
    }
}
