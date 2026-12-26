//! Runtime role resolution and the provenance of a model invocation (#109).
//!
//! At preparation the engine reads role definitions, provider priority and
//! user pins from the session's recorded settings. The resolver checks those
//! against the registered transports and model catalog. The frozen model
//! configuration references the chosen resolution and its immutable trace.

mod health;
mod resumed;
mod unserved;
pub use health::{HealthChange, HealthFailure, ProviderCooldown};
pub use unserved::Unserved;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use verona_catalog::model::{Catalog, CatalogError, Modality};
use verona_config::layer::LayerData;
use verona_config::load::{Config, ConfigError};
use verona_config::schema::Schema;
use verona_credentials::resolve::{CredentialError, CredentialResolver, EnvSource};
use verona_model::id::ObjectRef;
use verona_model::refs::Timestamp;
use verona_provider::adapter::{Credentials, ProviderAdapter};
use verona_roles::config::{RolesConfigError, load_roles};
use verona_roles::prefs::{
    ParamValue, ProviderPreferences, RolePreference, SessionOverride, Settings,
};
use verona_roles::resolve::{
    Availability, ModelCatalog, ModelInfo, ProviderAvailability, Resolution, ResolveError,
    Resolver, ResolverInput,
};
use verona_roles::role::RoleDef;
use verona_types::error::ErrorChain;
use verona_types::{AdapterId, BilledTokens, ModelId, ProviderId, ReasoningEffort, RoleId};

use crate::controls::{SessionSettings, SettingsError};
use crate::prepare::ModelConfig;
use crate::session::{Session, SessionError};

/// The registration key of the adapter a loop is started with.
///
/// The loop's caller gives it one adapter and no registration key for it, so
/// the loop registers that adapter under its adapter id. This is the one place
/// an adapter id becomes a registration key. An invocation without a
/// [`RecordedResolution`] was served by that adapter, so readers name its
/// provider the same way.
#[must_use]
pub fn primary_provider(adapter_id: &AdapterId) -> ProviderId {
    ProviderId::new(adapter_id.as_str())
}

/// The immutable record of why an invocation used this provider and model.
/// The invocation's `model_config_ref` points to a configuration that names
/// this record. The trace is its own content-addressed object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedResolution {
    /// The role requested by the caller.
    pub role: RoleId,
    /// The role that served the call after following any role fallbacks.
    pub served_by: RoleId,
    /// The provider selected from the registered transports.
    pub provider: ProviderId,
    /// The provider's model id.
    pub model: ModelId,
    /// Effective role and provider settings.
    pub settings: Settings,
    /// Content digest of the resolver's ordered decision trace.
    pub trace_ref: ObjectRef,
}

impl RecordedResolution {
    pub(crate) fn record(
        session: &Session,
        choice: &Resolution,
    ) -> Result<ObjectRef, SessionError> {
        let trace_ref = session.put_json(&choice.trace)?;
        session.put_json(&Self {
            role: choice.role.clone(),
            served_by: choice.served_by.clone(),
            provider: choice.provider.clone(),
            model: choice.model.clone(),
            settings: choice.settings.clone(),
            trace_ref,
        })
    }
}

/// Why the engine could not choose or configure a provider for this role.
#[derive(Debug, thiserror::Error)]
pub enum RoleError {
    /// The model catalog could not be loaded.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The bundled role definitions could not be loaded.
    #[error(transparent)]
    Defaults(#[from] toml::de::Error),
    /// The recorded configuration could not be read.
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// The stored configuration does not have the expected shape.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A role definition or preference was invalid.
    #[error(transparent)]
    Definitions(#[from] RolesConfigError),
    /// No eligible provider or model was found. The resolver includes the trace.
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    /// A selected parameter could not be represented in the request.
    #[error("invalid parameter {parameter} for role {role}: {detail}")]
    Parameter {
        /// The requested role.
        role: RoleId,
        /// The parameter's name.
        parameter: String,
        /// The type or value required.
        detail: String,
    },
}

/// A transport the engine may select. Credentials are held in memory.
#[derive(Debug, Clone)]
pub struct RoleProvider {
    /// The selected adapter.
    pub adapter: Arc<dyn ProviderAdapter>,
    /// The credentials for this transport, including `None` for a local provider.
    pub credentials: Credentials,
}

impl RoleProvider {
    pub(crate) fn fingerprint(&self, session: verona_model::id::SessionId) -> Option<String> {
        verona_provider::adapter::registration_fingerprint(
            session.as_uuid().as_bytes(),
            self.adapter.as_ref(),
            &self.credentials,
        )
    }
}

/// Provider selections, in the resolver's priority order. A hard pin has no
/// other candidate. Each fallback has its own trace and request settings.
#[derive(Debug)]
pub struct RoleCandidates {
    /// The first eligible choice.
    pub primary: Resolution,
    /// Remaining eligible choices after excluding earlier providers.
    pub fallbacks: Vec<Resolution>,
}

/// Why the host could not register a provider.
#[derive(Debug, Clone)]
struct Unusable {
    /// The whole reason, for the host and for the recorded traces.
    reason: String,
    /// The reason as a client gets it, without a path.
    client: String,
}

/// The available transports and the catalog used to resolve roles for an agent.
/// Register providers whose credentials are available. A local provider that
/// needs no credentials may be registered with [`Credentials::None`].
#[derive(Clone)]
pub struct RoleProviders {
    providers: BTreeMap<ProviderId, (RoleProvider, health::Health)>,
    oauth: BTreeMap<ProviderId, verona_credentials::oauth::OAuthAccount>,
    bindings: BTreeMap<ProviderId, CatalogBinding>,
    /// Why the host could not register a provider. Never has a registered one.
    unavailable: BTreeMap<ProviderId, Unusable>,
    /// See [`Self::advise_unavailable`].
    advice: Option<String>,
    /// Which cooldowns the session that uses this copy may cut short.
    resumed: resumed::Resumed,
    /// Replace it through [`Self::set_catalog`], which keeps bound adapters in step.
    pub(crate) catalog: Arc<Catalog>,
}

// Summarize the catalog, whose own `Debug` lists every model (#975).
impl std::fmt::Debug for RoleProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            providers,
            oauth,
            bindings,
            unavailable,
            advice,
            resumed,
            catalog,
        } = self;
        f.debug_struct("RoleProviders")
            .field("providers", providers)
            .field("oauth", oauth)
            .field("bindings", bindings)
            .field("unavailable", unavailable)
            .field("advice", advice)
            .field("resumed", resumed)
            .field("catalog_models", &catalog.len())
            .field("catalog_snapshot_date", &catalog.snapshot_date())
            .finish_non_exhaustive()
    }
}

/// Rebuilds an adapter for a model catalog. See [`RoleProviders::bind_catalog`].
#[derive(Clone)]
struct CatalogBinding(Arc<dyn Fn(Arc<Catalog>) -> Arc<dyn ProviderAdapter> + Send + Sync>);

impl std::fmt::Debug for CatalogBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CatalogBinding")
    }
}

impl RoleProviders {
    /// An empty registry with the given model catalog.
    #[must_use]
    pub fn new(catalog: Catalog) -> Self {
        Self {
            providers: BTreeMap::new(),
            oauth: BTreeMap::new(),
            bindings: BTreeMap::new(),
            unavailable: BTreeMap::new(),
            advice: None,
            resumed: resumed::Resumed::default(),
            catalog: Arc::new(catalog),
        }
    }

    /// Rebuilds the adapter registered under `id` whenever
    /// [`set_catalog`](Self::set_catalog) replaces this registry's catalog,
    /// as the engine does when a resumed session restores the catalog it
    /// recorded. Use this for an adapter that reads model capabilities from a
    /// catalog while lowering, so that lowering agrees with role resolution.
    /// `bind` returns the adapter to use with the given catalog. The
    /// registration keeps its credentials and health.
    ///
    /// Bind after registering `id`, with an adapter that already reads this
    /// registry's catalog. Registering or removing `id` drops the binding.
    pub fn bind_catalog(
        &mut self,
        id: impl Into<ProviderId>,
        bind: impl Fn(Arc<Catalog>) -> Arc<dyn ProviderAdapter> + Send + Sync + 'static,
    ) {
        self.bindings
            .insert(id.into(), CatalogBinding(Arc::new(bind)));
    }

    /// Replaces the catalog and rebuilds each bound adapter for it. The engine
    /// does this for a session that recorded its catalog. A host can do it on
    /// a clone, to resolve that session's roles before it opens the session.
    pub fn set_catalog(&mut self, catalog: Arc<Catalog>) {
        for (id, binding) in &self.bindings {
            if let Some((transport, _)) = self.providers.get_mut(id) {
                transport.adapter = (binding.0)(Arc::clone(&catalog));
            }
        }
        self.catalog = catalog;
    }

    /// Registers every transport credential for output and diagnostic redaction.
    pub fn register_secrets(&self, secrets: &verona_telemetry::init::SecretList) {
        for (role, _) in self.providers.values() {
            if let Credentials::ApiKey(key) | Credentials::BearerToken(key) = &role.credentials {
                secrets.add_credential(key);
            }
        }
    }

    pub(crate) fn supports_structured_output(&self, choice: &Resolution) -> bool {
        self.catalog
            .get(&choice.provider, &choice.model)
            .is_some_and(|m| m.features.structured_output)
    }

    /// Registers a callable transport and its credentials under the provider
    /// id used in role preferences. Returns the prior registration, if any.
    pub fn register(
        &mut self,
        id: impl Into<ProviderId>,
        adapter: Arc<dyn ProviderAdapter>,
        credentials: Credentials,
    ) -> Option<RoleProvider> {
        let id = id.into();
        self.oauth.remove(&id);
        self.bindings.remove(&id);
        self.unavailable.remove(&id);
        self.providers
            .insert(
                id,
                (
                    RoleProvider {
                        adapter,
                        credentials,
                    },
                    health::Health::default(),
                ),
            )
            .map(|(transport, _)| transport)
    }

    /// Registers a resolved API key or refreshable OAuth account.
    pub fn register_resolved(
        &mut self,
        id: impl Into<ProviderId>,
        adapter: Arc<dyn ProviderAdapter>,
        key: verona_credentials::resolve::ResolvedKey,
    ) -> Option<RoleProvider> {
        let id = id.into();
        let token = key.key;
        if let verona_credentials::resolve::KeySource::OAuth(account) = key.source {
            let prior = self.register(id.clone(), adapter, Credentials::BearerToken(token));
            self.oauth.insert(id, account);
            prior
        } else {
            self.register(id, adapter, Credentials::ApiKey(token))
        }
    }

    /// Says why `id` cannot be called, such as a missing key, and removes any
    /// registration for it.
    ///
    /// The errors of role resolution give the reason to the client, and each
    /// resolution that skips the provider records it in the session. It can
    /// name an environment variable or another credential source. Leave out
    /// the value of a credential, a header or URL that can hold one, and a
    /// path. For an error that can name a path, use
    /// [`set_no_key`](Self::set_no_key).
    pub fn set_unavailable(&mut self, id: impl Into<ProviderId>, reason: impl Into<String>) {
        let reason = reason.into();
        let client = reason.clone();
        self.set_unusable(id.into(), Unusable { reason, client });
    }

    /// Says that `id` cannot be called because `error` left it without a key,
    /// as [`set_unavailable`](Self::set_unavailable) does. The host and the
    /// recorded traces get the whole error. A client gets it
    /// [without paths](CredentialError::without_paths).
    pub fn set_no_key(&mut self, id: impl Into<ProviderId>, error: &CredentialError) {
        // These messages name the credential's source, never its value.
        let reason = ErrorChain::new(error).to_string();
        let client = error.without_paths();
        self.set_unusable(id.into(), Unusable { reason, client });
    }

    fn set_unusable(&mut self, id: ProviderId, why: Unusable) {
        self.providers.remove(&id);
        self.oauth.remove(&id);
        self.bindings.remove(&id);
        self.unavailable.insert(id, why);
    }

    /// A copy whose reasons for unavailable providers are the ones that a
    /// client gets. Resolve a role with it if a client reads the error. The
    /// engine needs the original, because a session records the whole reason.
    #[must_use]
    pub fn with_client_reasons(&self) -> Self {
        let mut copy = self.clone();
        for why in copy.unavailable.values_mut() {
            why.reason.clone_from(&why.client);
        }
        copy
    }

    /// The whole reason given to [`set_unavailable`](Self::set_unavailable) or
    /// [`set_no_key`](Self::set_no_key), unless the provider was registered
    /// since.
    #[must_use]
    pub fn unavailable(&self, provider: &ProviderId) -> Option<&str> {
        self.unavailable
            .get(provider)
            .map(|why| why.reason.as_str())
    }

    /// Ends the error that a client gets for an
    /// [unavailable](Self::set_unavailable) provider with `advice`. The engine
    /// keeps the providers that it was built with, so a host that runs on can
    /// say here how it takes up a new key. Recorded traces leave this out.
    pub fn advise_unavailable(&mut self, advice: impl Into<String>) {
        self.advice = Some(advice.into());
    }

    pub(crate) fn oauth_account(
        &self,
        provider: &ProviderId,
    ) -> Option<verona_credentials::oauth::OAuthAccount> {
        self.oauth.get(provider).cloned()
    }

    /// Registers a keyed adapter if its provider has a usable credential
    /// from the configured resolver. A missing key removes any old registration
    /// for that id and returns `false`. Either failure becomes the reason that
    /// the provider is [unavailable](Self::set_no_key).
    ///
    /// # Errors
    ///
    /// When a configured key source fails, such as an unreadable key file.
    pub fn register_api_key<E: EnvSource>(
        &mut self,
        id: impl Into<ProviderId>,
        adapter: Arc<dyn ProviderAdapter>,
        resolver: &CredentialResolver<E>,
    ) -> Result<bool, CredentialError> {
        let id = id.into();
        match resolver.resolve(&id) {
            Ok(key) => {
                self.register_resolved(id, adapter, key);
                Ok(true)
            }
            Err(error) => {
                self.set_no_key(id, &error);
                match error {
                    CredentialError::NotFound { .. } => Ok(false),
                    error => Err(error),
                }
            }
        }
    }

    /// Looks up the callable transport for a resolution.
    #[must_use]
    pub fn get(&self, provider: &ProviderId) -> Option<&RoleProvider> {
        self.providers.get(provider).map(|(transport, _)| transport)
    }

    /// Restores the cooldowns that `session` recorded. If it has run before, it
    /// may [cut some of them short](resumed).
    pub(crate) fn restore_health(&mut self, session: &Session) -> Result<(), SettingsError> {
        #[derive(Deserialize)]
        struct Diagnostic {
            provider_health: Option<HealthChange>,
        }
        // Older captures and external diagnostics may have no health metadata.
        // Replaying the same observation is idempotent across shared registries.
        let mut observed: Vec<_> = session
            .state()
            .invocations
            .records()
            .filter_map(|record| {
                Some((
                    record.input.observed_through_seq,
                    *record.transport_attempts.last()?,
                ))
            })
            .collect();
        observed.sort_unstable_by_key(|(seq, _)| *seq);
        for (_, reference) in observed {
            let object = session.store().get(reference.as_digest())?;
            if let Ok(Diagnostic {
                provider_health: Some(change),
            }) = serde_json::from_slice(&object.bytes)
            {
                let outage = change.evidence();
                if let Some(expected) = &outage.registration
                    && let Some(transport) = self.get(&outage.provider)
                    && transport.fingerprint(outage.session).as_ref() == Some(expected)
                {
                    self.observe_health(&change);
                }
            }
        }
        if session.epoch().is_some() {
            self.resumed = resumed::Resumed::at(session.env().clock.now());
        }
        Ok(())
    }

    pub(crate) fn observe_health(&self, change: &HealthChange) {
        if let Some((_, health)) = self.providers.get(&change.evidence().provider) {
            health.observe(change);
        }
    }

    /// The recovery to record if a call to `provider` that starts `now`
    /// succeeds. `None` if the provider has no failure to recover from.
    pub(crate) fn recovery(&self, provider: &ProviderId, now: Timestamp) -> Option<HealthChange> {
        self.providers
            .get(provider)?
            .1
            .last_outage()
            .filter(|outage| now >= outage.retry_at || self.may_cut(outage, now))
            .map(HealthChange::Recovered)
    }

    /// Resolves a named role against the session's journaled settings.
    ///
    /// # Errors
    ///
    /// Returns the resolver's typed failure when no candidate can serve the
    /// role, or an error materializing its configuration.
    pub fn candidates(
        &self,
        settings: &SessionSettings,
        role: &RoleId,
    ) -> Result<RoleCandidates, RoleError> {
        use verona_types::time::{Clock as _, SystemClock};
        self.candidates_at(settings, role, SystemClock.now())
    }

    pub(crate) fn candidates_at(
        &self,
        settings: &SessionSettings,
        role: &RoleId,
        now: Timestamp,
    ) -> Result<RoleCandidates, RoleError> {
        let input = resolver_input(settings)?;
        let mut available = self.remaining_at(now);
        let primary = match Resolver::new(&input, &available, self).resolve(role) {
            Ok(primary) => primary,
            Err(error) => {
                // No other provider follows this one. If the call fails, the
                // person gets its error.
                let fallbacks = Vec::new();
                return match available.cut_short(&input, role, now, &error) {
                    Some(primary) => Ok(RoleCandidates { primary, fallbacks }),
                    None => Err(error.into()),
                };
            }
        };
        available.selected.insert(primary.provider.clone());
        let mut fallbacks = Vec::new();
        while available.selected.len() < self.providers.len() {
            let Ok(candidate) = Resolver::new(&input, &available, self).resolve(role) else {
                break;
            };
            available.selected.insert(candidate.provider.clone());
            fallbacks.push(candidate);
        }
        Ok(RoleCandidates { primary, fallbacks })
    }

    pub(crate) fn remaining_at(&self, now: Timestamp) -> RemainingProviders<'_> {
        let unhealthy = self
            .providers
            .iter()
            .filter_map(|(id, (_, health))| {
                let outage = health.last_outage()?;
                (now < outage.retry_at).then(|| (id.clone(), outage))
            })
            .collect();
        RemainingProviders {
            registry: self,
            selected: BTreeSet::new(),
            unhealthy,
        }
    }
}

pub(crate) struct RemainingProviders<'a> {
    registry: &'a RoleProviders,
    selected: BTreeSet<ProviderId>,
    unhealthy: BTreeMap<ProviderId, ProviderCooldown>,
}

impl ProviderAvailability for RemainingProviders<'_> {
    fn availability(&self, provider: &ProviderId) -> Availability {
        if self.selected.contains(provider) {
            Availability::Unavailable {
                reason: "selected earlier in the fallback order".into(),
            }
        } else if let Some(outage) = self.unhealthy.get(provider) {
            Availability::Unavailable {
                reason: outage.reason(),
            }
        } else if self.registry.get(provider).is_some() {
            Availability::Available
        } else {
            Availability::Unavailable {
                reason: self
                    .registry
                    .unavailable(provider)
                    .unwrap_or("no callable transport and credentials registered")
                    .into(),
            }
        }
    }
}

/// See [`ModelCatalog::model_id`].
fn model_id(catalog: &Catalog, provider: &ProviderId, name: &ModelId) -> Option<ModelId> {
    catalog.get(provider, name).map(|found| found.id.clone())
}

/// Replaces the name that a client or a parent session chose a model by with
/// the model's id, before a session records it. Another session can look the
/// choice up in a later catalog, where an alias can be another model's (#1490).
/// A name that `catalog` does not know stays, because it can still be an id.
pub(crate) fn use_model_id(catalog: &Catalog, provider: &ProviderId, name: &mut ModelId) {
    if let Some(id) = model_id(catalog, provider, name) {
        *name = id;
    }
}

impl ModelCatalog for RoleProviders {
    fn model_info(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelInfo> {
        let found = self.catalog.get(provider, model)?;
        Some(ModelInfo {
            kind: found.kind,
            tools: found.features.tools,
            reasoning: found.features.reasoning,
            vision: found.modalities.accepts(&Modality::Image),
            context_window: Some(found.context_window),
        })
    }

    fn model_id(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelId> {
        model_id(&self.catalog, provider, model)
    }

    fn data_retention(&self, provider: &ProviderId, model: &ModelId) -> Option<Duration> {
        self.catalog.data_retention(provider, model)
    }
}

/// The role definitions, preferences, priority and pins that `settings`
/// records, as [`RoleProviders::candidates`] resolves them. A host can resolve
/// them again with its own availability check, such as one that says why a
/// provider is not registered.
///
/// # Errors
///
/// When the recorded configuration does not define valid roles.
pub fn resolver_input(settings: &SessionSettings) -> Result<ResolverInput, RoleError> {
    let config = Config::from_layers(
        Schema::builtin(),
        vec![LayerData::defaults(settings.ambient.clone())],
    )?;
    let mut input = load_roles(&config)?.input;
    if !settings.ambient.contains_key("roles") && !settings.ambient.contains_key("providers") {
        // Journals from the single-adapter API record one default model
        // and allow the client to choose a role. Express that as a normal
        // preference so these invocations go through the same resolver.
        let provider = settings.startup_provider()?.clone();
        let model = settings.loop_config()?.model.model.clone();
        input.roles.insert(RoleId::new("main"), RoleDef::default());
        input
            .roles
            .insert(settings.role.clone(), RoleDef::default());
        for pinned in settings.overrides.keys() {
            input.roles.insert(pinned.clone(), RoleDef::default());
        }
        input.priority.global.push(provider.clone());
        input.providers.insert(
            provider,
            ProviderPreferences {
                default: Some(RolePreference::new(model)),
                ..Default::default()
            },
        );
    }
    for (id, pin) in &settings.overrides {
        let mut selection = SessionOverride::new(pin.provider.clone(), pin.model.clone());
        selection.effort = pin.effort.map(ReasoningEffort::from);
        input.overrides.insert(id.clone(), selection);
    }
    Ok(input)
}

/// The model configuration for `resolution` on `adapter`.
///
/// Role parameters the canonical request has no field for become request
/// extras under the key the adapter reads for this model
/// ([`WireDialect::extras_key`](verona_provider::adapter::WireDialect::extras_key)),
/// so a Bedrock or Vertex Claude role sends them as Messages fields.
pub(crate) fn model_config(
    base: &ModelConfig,
    resolution: &Resolution,
    adapter: &dyn ProviderAdapter,
) -> Result<ModelConfig, RoleError> {
    let mut model = base.clone();
    model.model = resolution.model.clone();
    let adapter_id = adapter.info().id;
    let extras_key = adapter.dialect(&model.model).extras_key(&adapter_id);
    if let Some(effort) = resolution.settings.effort {
        model.reasoning.get_or_insert_with(Default::default).effort = Some(effort);
    }
    for (name, value) in &resolution.settings.params {
        let invalid = |detail: &str| RoleError::Parameter {
            role: resolution.role.clone(),
            parameter: name.clone(),
            detail: detail.into(),
        };
        match (name.as_str(), value) {
            ("max_output_tokens", ParamValue::Integer(max)) => {
                // The request cap is wider, but the Anthropic and OpenAI APIs
                // take 32 bits, so a larger value is refused here, as a
                // configuration error, rather than when a request lowers.
                #[expect(
                    clippy::map_err_ignore,
                    reason = "the conversion error says only that the number does not fit, which the message says with the limit"
                )]
                let max = u32::try_from(*max)
                    .map_err(|_| invalid("expected a nonnegative 32-bit integer"))?;
                model.output.max_output_tokens = Some(BilledTokens::new(max.into()));
            }
            ("max_output_tokens", _) => {
                return Err(invalid("expected a nonnegative 32-bit integer"));
            }
            ("parallel_tool_calls", ParamValue::Bool(enabled)) => {
                model.parallel_tool_calls = Some(*enabled);
            }
            ("parallel_tool_calls", _) => return Err(invalid("expected a boolean")),
            ("stop_sequences", ParamValue::List(items)) => {
                model.output.stop_sequences = items
                    .iter()
                    .map(|v| match v {
                        ParamValue::String(s) => Ok(s.clone()),
                        _ => Err(invalid("expected an array of strings")),
                    })
                    .collect::<Result<_, _>>()?;
            }
            ("stop_sequences", _) => return Err(invalid("expected an array of strings")),
            _ => {
                let value =
                    serde_json::to_value(value).map_err(|error| invalid(&error.to_string()))?;
                if contains_null(&value) {
                    // ParamValue has no null variant. JSON produces null only for
                    // a non-finite TOML float, which cannot go in a request.
                    return Err(invalid("non-finite number in provider settings"));
                }
                model
                    .extras
                    .entry(extras_key.clone())
                    .or_default()
                    .insert(name.clone(), value);
            }
        }
    }
    Ok(model)
}

fn contains_null(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Array(items) => items.iter().any(contains_null),
        serde_json::Value::Object(items) => items.values().any(contains_null),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use verona_config::load::Loader;
    use verona_content::item::{Item, Role};
    use verona_model::id::InvocationId;
    use verona_protocol::command::{Control, Effort as ClientEffort};
    use verona_protocol::event::{ClientEvent, Durable, Ephemeral, ErrorKind};
    use verona_provider::adapter::AdapterInfo;
    use verona_roles::resolve::{SkipReason, Trace};
    use verona_store::journal::SqliteJournal;
    use verona_store::objects::MemoryObjectStore;
    use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
    use verona_tools::registry::ToolRegistry;
    use verona_types::secret::ExposeSecret;

    use super::*;
    use crate::controls::read_object;
    use crate::r#loop::{AgentLoop, LoopConfig, LoopError, LoopSetup};
    use crate::prepare::{FrozenModelConfig, RequestPreamble};
    use crate::session::SessionEnv;

    #[test]
    fn debug_output_summarizes_the_catalogs() {
        use verona_provider_anthropic::client::AnthropicClient;
        use verona_provider_openai::client::OpenAiClient;
        use verona_types::secret::Secret;

        const KEY: &str = "fixture-key-never-printed";
        let catalog = verona_catalog::snapshot::bundled().expect("bundled catalog");
        let mut providers = RoleProviders::new(catalog.clone());
        providers.register(
            "alpha",
            Arc::new(AnthropicClient::new().expect("client builds")),
            Credentials::ApiKey(Secret::new(KEY)),
        );
        providers.register(
            "beta",
            Arc::new(OpenAiClient::new().expect("client builds")),
            Credentials::BearerToken(Secret::new(KEY)),
        );
        providers.bind_catalog("beta", |catalog| {
            Arc::new(
                OpenAiClient::new()
                    .expect("client builds")
                    .with_catalog(catalog),
            )
        });
        let debug = format!("{providers:?}");
        // The registry's own catalog, and the one each client holds.
        for shown in [
            format!("catalog_models: {}", catalog.len()),
            format!("catalog_snapshot_date: {:?}", catalog.snapshot_date()),
        ] {
            assert_eq!(debug.matches(&shown).count(), 3, "{shown} in {debug}");
        }
        for shown in [
            "AnthropicClient {",
            "OpenAiClient {",
            "oauth: {}",
            r#"bindings: {ProviderId("beta"): CatalogBinding}"#,
        ] {
            assert!(debug.contains(shown), "no {shown} in {debug}");
        }
        for model in catalog.models() {
            assert!(!debug.contains(model.id.as_str()), "{} is listed", model.id);
        }
        assert!(!debug.contains(KEY));
    }

    #[test]
    fn a_role_output_cap_must_fit_the_32_bit_api_fields() {
        let resolution = |max: i64| Resolution {
            role: RoleId::from("main"),
            served_by: RoleId::from("main"),
            provider: ProviderId::from("alpha"),
            model: ModelId::from("one"),
            settings: Settings {
                effort: None,
                params: [("max_output_tokens".to_owned(), ParamValue::Integer(max))].into(),
            },
            trace: Trace::default(),
        };
        let base = ModelConfig::new("one");
        let adapter = scripted("adapter-a");
        let largest = model_config(&base, &resolution(u32::MAX.into()), adapter.as_ref())
            .expect("the largest 32-bit cap");
        assert_eq!(
            largest.output.max_output_tokens,
            Some(BilledTokens::new(u32::MAX.into()))
        );
        for max in [i64::from(u32::MAX) + 1, i64::MAX, -1] {
            let error = model_config(&base, &resolution(max), adapter.as_ref())
                .expect_err("does not fit 32 bits");
            assert_eq!(
                error.to_string(),
                "invalid parameter max_output_tokens for role main: \
                 expected a nonnegative 32-bit integer"
            );
        }
    }

    fn configured(order: &[&str]) -> Config {
        let config = toml::toml! {
            [roles.main]
            params = { max_output_tokens = 20, parallel_tool_calls = false }
            [roles.summary]
            fallback = "main"
            [providers.alpha.roles.main]
            model = "one"
            effort = "low"
            [providers.beta.roles.main]
            model = "two"
            effort = "high"
            params = { temperature = 0.25, max_output_tokens = 42 }
        };
        let order: Vec<_> = order.iter().map(|name| format!("'{name}'")).collect();
        Loader::new()
            .defaults(config)
            .flag(format!("providers.priority.global=[{}]", order.join(",")))
            .load()
            .expect("config")
    }

    fn scripted(name: &str) -> Arc<ScriptedProvider> {
        Arc::new(ScriptedProvider::new(
            Script::new()
                .adapter_info(AdapterInfo::new(name, "test"))
                .turns((0..4).map(|_| Turn::new().text("done"))),
        ))
    }

    struct Harness {
        agent: AgentLoop,
        alpha: Arc<ScriptedProvider>,
        beta: Arc<ScriptedProvider>,
    }

    fn harness(config: &Config) -> Harness {
        let alpha = scripted("adapter-a");
        let beta = scripted("adapter-b");
        let mut providers = RoleProviders::new(Catalog::default());
        providers.register(
            "alpha",
            Arc::<ScriptedProvider>::clone(&alpha),
            Credentials::None,
        );
        providers.register(
            "beta",
            Arc::<ScriptedProvider>::clone(&beta),
            Credentials::None,
        );
        let session = Session::create(SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().expect("journal")),
            Arc::new(MemoryObjectStore::new()),
        ))
        .expect("session");
        let setup = LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(&alpha),
            credentials: Credentials::None,
            preamble: RequestPreamble::default(),
            tools: Arc::new(ToolRegistry::new()),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("legacy-default")),
        };
        let agent = AgentLoop::start_with_providers(session, setup, Some(config), providers)
            .expect("engine");
        Harness { agent, alpha, beta }
    }

    async fn invoke(agent: &mut AgentLoop) -> InvocationId {
        agent.submit(&Item::text(Role::User, "go")).expect("submit");
        agent.run().await.expect("run").invocations[0]
    }

    fn recorded(session: &Session, invocation: InvocationId) -> RecordedResolution {
        let input = &session
            .state()
            .invocations
            .get(invocation)
            .expect("invocation")
            .input;
        let frozen: FrozenModelConfig =
            read_object(session, input.model_config_ref).expect("frozen model");
        let record: RecordedResolution =
            read_object(session, frozen.role_resolution_ref.expect("role ref")).expect("role");
        let trace: Trace = read_object(session, record.trace_ref).expect("trace");
        assert_ne!(trace.steps(), []);
        assert_eq!(frozen.config.model.as_str(), record.model.as_str());
        record
    }

    #[test]
    fn the_shipped_roles_resolve_against_the_bundled_catalog() {
        let mut registry =
            RoleProviders::new(verona_catalog::snapshot::bundled().expect("catalog"));
        registry.register("openai", scripted("openai"), Credentials::None);
        let mut settings = SessionSettings::default();
        settings.ambient = verona_roles::defaults::builtin_table().expect("role definitions");
        let candidate = registry
            .candidates(&settings, &"main".into())
            .expect("openai serves main")
            .primary;
        assert_eq!(candidate.provider.as_str(), "openai");
        assert_eq!(candidate.role.as_str(), "main");
        assert!(
            registry
                .model_info(&candidate.provider, &candidate.model)
                .expect("in catalog")
                .tools
        );
    }

    #[test]
    fn role_parameters_go_under_the_extras_key_of_the_adapter_dialect() {
        use verona_provider::adapter::WireDialect;

        let mut registry = RoleProviders::new(Catalog::default());
        registry.register("beta", scripted("beta"), Credentials::None);
        let mut settings = SessionSettings::default();
        settings.ambient = configured(&["beta"]).values().clone();
        let choice = registry
            .candidates(&settings, &"main".into())
            .expect("beta serves main")
            .primary;
        for (id, dialect, key) in [
            ("bedrock", WireDialect::Messages, "anthropic"),
            ("vertex", WireDialect::Messages, "anthropic"),
            ("azure.r.d", WireDialect::Responses, "azure.r.d"),
            ("lab", WireDialect::ChatCompletions, "lab"),
        ] {
            let adapter = ScriptedProvider::new(
                Script::new()
                    .adapter_info(AdapterInfo::new(id, "test"))
                    .dialect(dialect),
            );
            let config =
                model_config(&ModelConfig::new("base"), &choice, &adapter).expect("settings");
            assert_eq!(config.model.as_str(), "two");
            assert_eq!(config.output.max_output_tokens, Some(BilledTokens::new(42)));
            assert_eq!(config.extras.len(), 1, "{id}");
            assert_eq!(config.extras[key]["temperature"], 0.25, "{id}");
        }
    }

    #[tokio::test]
    async fn the_extended_cache_lifetime_follows_the_messages_dialect() {
        use verona_provider::adapter::WireDialect;
        use verona_provider::request::CacheTtl;

        let config = Loader::new()
            .defaults(configured(&["beta"]).values().clone())
            .flag("prompt_cache.anthropic_ttl='1h'")
            .load()
            .expect("config");
        for (id, dialect, expected) in [
            ("bedrock", WireDialect::Messages, CacheTtl::Extended),
            ("azure.r.d", WireDialect::Responses, CacheTtl::Default),
        ] {
            let mut h = harness(&config);
            let adapter = Arc::new(ScriptedProvider::new(
                Script::new()
                    .adapter_info(AdapterInfo::new(id, "test"))
                    .dialect(dialect)
                    .turn(Turn::new().text("done")),
            ));
            h.agent.providers.register(
                "beta",
                Arc::<ScriptedProvider>::clone(&adapter),
                Credentials::None,
            );
            invoke(&mut h.agent).await;
            let request = &adapter.canonical_requests()[0];
            let ttls: Vec<_> = request
                .items
                .iter()
                .filter_map(|item| item.cache_breakpoint.map(|b| b.ttl))
                .collect();
            assert!(!ttls.is_empty(), "{id}");
            assert!(ttls.iter().all(|ttl| *ttl == expected), "{id}: {ttls:?}");
        }
    }

    #[test]
    fn only_transports_with_resolved_keys_enter_the_registry() {
        use verona_credentials::resolve::{CredentialsConfig, default_env_vars};
        let mut providers = RoleProviders::new(Catalog::default());
        let adapter = scripted("keyed");
        let config = CredentialsConfig::default();
        let [name] = default_env_vars(&"anthropic".into()) else {
            panic!("anthropic has one default key variable");
        };
        let available = CredentialResolver::with_env(
            config.clone(),
            BTreeMap::from([(name.to_string(), "test-only".to_owned())]),
            None,
        );
        let missing = CredentialResolver::with_env(config, BTreeMap::new(), None);
        assert!(
            providers
                .register_api_key(
                    "anthropic",
                    Arc::<ScriptedProvider>::clone(&adapter),
                    &available
                )
                .expect("available")
        );
        assert!(
            matches!(&providers.get(&"anthropic".into()).expect("registered").credentials, Credentials::ApiKey(key) if key.expose_secret() == "test-only")
        );
        assert!(
            !providers
                .register_api_key("anthropic", adapter, &missing)
                .expect("unavailable")
        );
        let id = ProviderId::from("anthropic");
        assert!(providers.get(&id).is_none());
        let reason = providers.unavailable(&id).expect("a reason");
        assert!(reason.contains("no credentials for provider `anthropic`"));
        let settings = resolver_settings(&["anthropic"]);
        let error = providers
            .candidates(&settings, &"main".into())
            .expect_err("no provider is registered");
        let RoleError::Resolve(error) = error else {
            panic!("{error}")
        };
        assert!(error.trace().to_string().contains(reason));
        providers.register(id.clone(), scripted("anthropic"), Credentials::None);
        assert_eq!(providers.unavailable(&id), None);
    }

    fn resolver_settings(order: &[&str]) -> SessionSettings {
        let mut settings = SessionSettings::default();
        settings.ambient = configured(order).values().clone();
        settings
    }

    /// The reason that the resolver gave for skipping `alpha`.
    fn why_alpha(trace: &Trace) -> &SkipReason {
        let mut skipped = trace.skipped();
        let (_, provider, reason) = skipped.next().expect("a skipped provider");
        assert_eq!(provider.as_str(), "alpha");
        assert_eq!(skipped.next(), None);
        reason
    }

    #[tokio::test]
    async fn a_recorded_trace_gives_the_reason_of_the_host_without_its_advice() {
        let mut h = harness(&configured(&["alpha", "beta"]));
        let providers = &mut h.agent.providers;
        providers.set_unavailable("alpha", "checked environment variable ALPHA_KEY");
        providers.advise_unavailable("restart the host");
        let invocation = invoke(&mut h.agent).await;
        let record = recorded(h.agent.session(), invocation);
        assert_eq!(record.provider.as_str(), "beta");
        let trace: Trace = read_object(h.agent.session(), record.trace_ref).expect("trace");
        assert_eq!(
            why_alpha(&trace),
            &SkipReason::Unavailable {
                detail: "checked environment variable ALPHA_KEY".into()
            }
        );
    }

    #[test]
    fn a_trace_recorded_before_the_host_gave_reasons_still_reads() {
        let recorded = concat!(
            r#"[{"step":"role","role":"main","kind":"llm","requirements":{"tools":false,"vision":false,"reasoning":false},"providers":["alpha","beta"],"priority":"global"},"#,
            r#"{"step":"skip","role":"main","provider":"alpha","reason":{"reason":"unavailable","detail":"no callable transport and credentials registered"}},"#,
            r#"{"step":"select","role":"main","provider":"beta","model":"two","source":"role","known_model":false}]"#,
        );
        let trace: Trace = serde_json::from_str(recorded).expect("trace");
        assert_eq!(
            why_alpha(&trace).to_string(),
            "unavailable (no callable transport and credentials registered)"
        );
        assert_eq!(serde_json::to_string(&trace).expect("JSON"), recorded);
    }

    #[tokio::test]
    async fn the_client_learns_why_each_provider_was_skipped_and_what_to_do_about_a_key() {
        // Without a model for the role, a key for `gamma` would not help.
        let config = configured(&["alpha", "gamma", "beta"]);
        for (registered, expected) in [
            (
                false,
                "no provider can serve role `main` or its fallbacks: alpha: unavailable \
                 (checked ALPHA_KEY); gamma: no preference for this role; beta: unavailable \
                 (no callable transport and credentials registered); restart the host",
            ),
            // No provider lacks a key that would help.
            (
                true,
                "no provider can serve role `main` or its fallbacks: alpha: one is not in the \
                 catalog, so requirements cannot be checked; gamma: no preference for this \
                 role; beta: unavailable (no callable transport and credentials registered)",
            ),
        ] {
            let config = Loader::new()
                .defaults(config.values().clone())
                .flag(format!("roles.main.requirements={{tools={registered}}}"))
                .load()
                .expect("config");
            let mut h = harness(&config);
            let mut events = h.agent.subscribe();
            let providers = &mut h.agent.providers;
            providers.providers.remove(&ProviderId::from("beta"));
            if !registered {
                providers.set_unavailable("alpha", "checked ALPHA_KEY");
            }
            providers.set_unavailable("gamma", "checked GAMMA_KEY");
            providers.advise_unavailable("restart the host");
            h.agent
                .submit(&Item::text(Role::User, "go"))
                .expect("submit");
            assert!(matches!(
                h.agent.run().await,
                Err(LoopError::Role(RoleError::Resolve(
                    ResolveError::Unresolved { .. }
                )))
            ));
            let ClientEvent::Ephemeral(event) = events.try_recv().expect("error") else {
                panic!("not an error")
            };
            let Ephemeral::Error { error } = &event.event else {
                panic!("{event:?}")
            };
            assert_eq!(error.kind, ErrorKind::RoleResolution);
            assert_eq!(error.message, expected);
        }
    }

    #[tokio::test]
    async fn dispatch_requires_a_current_oauth_grant_and_static_registration_replaces_it() {
        use verona_credentials::{
            keychain::CredentialStore,
            oauth::OAuthAccount,
            resolve::{KeySource, ResolvedKey},
        };
        use verona_types::secret::Secret;

        let home = tempfile::tempdir().expect("isolated home");
        let layout = verona_config::paths::StorageLayout::under_home(home.path());
        let account = OAuthAccount::new(
            &CredentialStore::new(&layout),
            "alpha".parse().expect("valid credential name"),
        );
        let mut run = harness(&configured(&["alpha"]));
        let id = ProviderId::from("alpha");
        run.agent.providers.register_resolved(
            id.clone(),
            Arc::<ScriptedProvider>::clone(&run.alpha),
            ResolvedKey {
                key: Secret::new("synthetic-stale-token"),
                source: KeySource::OAuth(account.clone()),
            },
        );
        assert_eq!(run.agent.providers.oauth_account(&id), Some(account));
        assert!(matches!(
            &run.agent.providers.get(&id).expect("registration").credentials,
            Credentials::BearerToken(secret) if secret.expose_secret() == "synthetic-stale-token"
        ));

        // An empty isolated home has no provisioned native account. Dispatch
        // must re-read it and fail before handing the prior token to the adapter.
        run.agent
            .submit(&Item::text(Role::User, "go"))
            .expect("submit");
        assert!(matches!(
            run.agent.run().await,
            Err(LoopError::Invocation {
                reason: crate::r#loop::InvocationFailure::Provider(
                    verona_provider::error::ProviderError::Auth(_)
                ),
                ..
            })
        ));
        assert_eq!(run.alpha.remaining(), 4);

        run.agent.providers.register(
            id.clone(),
            Arc::<ScriptedProvider>::clone(&run.alpha),
            Credentials::None,
        );
        assert_eq!(run.agent.providers.oauth_account(&id), None);
        invoke(&mut run.agent).await;
        assert_eq!(run.alpha.requests().len(), 1);
    }

    proptest::proptest! {
        #[test]
        fn candidates_follow_the_order_of_distinct_callable_providers(
            order in proptest::collection::vec(0usize..3, 0..12),
            registered in (proptest::bool::ANY, proptest::bool::ANY),
        ) {
            let ids = ["alpha", "beta", "missing"];
            let order: Vec<_> = order.iter().map(|i| ids[*i]).collect();
            let mut settings = SessionSettings::default();
            settings.ambient = configured(&order).values().clone();
            let mut registry = RoleProviders::new(Catalog::default());
            for (id, enabled) in [("alpha", registered.0), ("beta", registered.1)] {
                if enabled {
                    registry.register(id, scripted(id), Credentials::None);
                }
            }
            let mut expected = Vec::new();
            for id in order {
                if registry.get(&id.into()).is_some() && !expected.contains(&id) {
                    expected.push(id);
                }
            }
            let candidates = registry.candidates(&settings, &"main".into());
            if expected.is_empty() {
                let unresolved = matches!(candidates, Err(RoleError::Resolve(ResolveError::Unresolved { .. })));
                proptest::prop_assert!(unresolved);
            } else {
                let candidates = candidates.expect("eligible");
                let actual: Vec<_> = std::iter::once(&candidates.primary).chain(&candidates.fallbacks)
                    .map(|r| r.provider.as_str()).collect();
                proptest::prop_assert_eq!(actual, expected);
            }
        }
    }

    #[tokio::test]
    async fn nonfinite_nested_request_settings_fail_before_dispatch() {
        let configured = Loader::new()
            .defaults(configured(&["alpha"]).values().clone())
            .flag("providers.alpha.roles.main.params.scores=[1.0, nan]")
            .load()
            .expect("config");
        let mut h = harness(&configured);
        h.agent
            .submit(&Item::text(Role::User, "go"))
            .expect("submit");
        assert!(
            matches!(h.agent.run().await, Err(LoopError::Role(RoleError::Parameter { parameter, .. })) if parameter == "scores")
        );
        assert_eq!(h.alpha.canonical_requests(), []);
    }

    #[tokio::test]
    async fn recorded_priority_selects_the_transport_and_its_request_settings() {
        let mut h = harness(&configured(&["unavailable", "alpha", "beta"]));
        let first = invoke(&mut h.agent).await;
        assert_eq!(h.alpha.canonical_requests()[0].model.as_str(), "one");
        assert_eq!(h.beta.canonical_requests(), []);
        h.agent
            .session_mut()
            .apply_config(&configured(&["beta", "alpha"]))
            .expect("new priority");
        let second = invoke(&mut h.agent).await;
        let requests = h.beta.canonical_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model.as_str(), "two");
        assert_eq!(
            requests[0].output.max_output_tokens,
            Some(BilledTokens::new(42))
        );
        assert_eq!(requests[0].parallel_tool_calls, Some(false));
        // Scripted adapters speak Messages unless told otherwise, so the
        // parameter goes where every Messages adapter reads it.
        assert_eq!(requests[0].extras["anthropic"]["temperature"], 0.25);
        assert_eq!(
            requests[0].reasoning.expect("reasoning").effort,
            Some(ReasoningEffort::High)
        );

        let session = h.agent.into_session();
        let replay = Session::open(session.env().clone(), session.id()).expect("replay");
        let one = recorded(&replay, first);
        let two = recorded(&replay, second);
        assert_eq!(one.role.as_str(), "main");
        assert_eq!(one.provider.as_str(), "alpha");
        assert_eq!(two.provider.as_str(), "beta");
        assert_eq!(two.settings.effort, Some(ReasoningEffort::High));
        assert_ne!(one.trace_ref, two.trace_ref);
        assert_eq!(session.state(), replay.state());
    }

    #[tokio::test]
    async fn fallback_role_and_user_pin_are_visible_in_the_stream_and_record() {
        let mut h = harness(&configured(&["alpha", "beta"]));
        let mut events = h.agent.subscribe();
        h.agent
            .session_mut()
            .set_control(Control::Role {
                role: "summary".into(),
            })
            .expect("role");
        let first = invoke(&mut h.agent).await;
        let original = recorded(h.agent.session(), first);
        assert_eq!(original.role.as_str(), "summary");
        assert_eq!(original.served_by.as_str(), "main");
        assert!(
            matches!(events.try_recv().expect("start"), ClientEvent::Durable(event) if matches!(&event.event, Durable::InvocationStarted { role, provider, .. } if role.as_str() == "summary" && provider.as_str() == "alpha"))
        );

        h.agent
            .session_mut()
            .set_control(Control::ModelOverride {
                role: "summary".into(),
                provider: "beta".into(),
                model: "pinned".into(),
                effort: Some(ClientEffort::Max),
            })
            .expect("pin");
        let second = invoke(&mut h.agent).await;
        let pinned = recorded(h.agent.session(), second);
        assert_eq!(pinned.served_by.as_str(), "summary");
        assert_eq!(pinned.provider.as_str(), "beta");
        assert_eq!(pinned.model.as_str(), "pinned");
        assert_eq!(pinned.settings.effort, Some(ReasoningEffort::Max));
        assert_eq!(recorded(h.agent.session(), first), original);
        assert_eq!(h.beta.canonical_requests()[0].model.as_str(), "pinned");

        let reader = h.agent.session().reader();
        drop(h.agent);
        let replay: Vec<_> = futures::TryStreamExt::try_collect(
            reader
                .subscribe(verona_model::id::Seq::ZERO)
                .await
                .expect("history"),
        )
        .await
        .expect("project history");
        let starts: Vec<_> = replay
            .into_iter()
            .filter_map(|e| match e {
                ClientEvent::Durable(e) => match e.event {
                    Durable::InvocationStarted {
                        role,
                        provider,
                        model,
                        ..
                    } => Some((role, provider, model)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            [
                ("summary".into(), "alpha".into(), "one".into()),
                ("summary".into(), "beta".into(), "pinned".into()),
            ]
        );
    }

    #[tokio::test]
    async fn a_resolver_failure_reaches_the_client_before_dispatch() {
        let mut h = harness(&configured(&["alpha"]));
        let mut events = h.agent.subscribe();
        h.agent
            .session_mut()
            .set_control(Control::Role {
                role: "typo".into(),
            })
            .expect("role");
        h.agent
            .submit(&Item::text(Role::User, "go"))
            .expect("submit");
        assert!(
            matches!(h.agent.run().await, Err(LoopError::Role(RoleError::Resolve(ResolveError::UnknownRole { role, .. }))) if role.as_str() == "typo")
        );
        assert!(
            matches!(events.try_recv().expect("error"), ClientEvent::Ephemeral(event) if matches!(&event.event, Ephemeral::Error { error } if error.kind == ErrorKind::RoleResolution && error.message.contains("typo")))
        );
        assert_eq!(h.agent.session().state().invocations.records().count(), 0);
        assert_eq!(h.alpha.canonical_requests(), []);
        assert_eq!(h.beta.canonical_requests(), []);
    }
}
