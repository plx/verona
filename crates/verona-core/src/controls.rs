//! Journaled configuration, session controls and initial policies (#108, #655).
//!
//! The reducer retains each `config.applied` in journal order. Its immutable
//! object contains the values the engine observed. Reading these objects is
//! enough to run with the same configuration after reopening the session.
//! Credentials stay with the transport.
//!
//! A user setting is a `user_action` layer (spec 3.1). Each invocation
//! observes the controls when its input is prepared. Changing a setting
//! after that boundary leaves the frozen request intact.

mod trust;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use verona_catalog::model::Catalog;
use verona_config::layer::{KeyPath, Layer, LayerData, Origin};
use verona_config::load::{Config, ConfigError, merge};
use verona_config::schema::{
    ASK_USER, BUDGETS, CHECKS, PROMPT_CACHE, PROVIDERS, ROLES, default_permission_mode_key,
};
use verona_model::apply::Payload;
use verona_model::control::{ConfigApplied, ConfigLayer};
use verona_model::id::{ObjectRef, PolicyId};
use verona_model::policy::PolicySet;
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::state::SessionState;
use verona_protocol::command::{Control, Effort};
use verona_provider::request::CacheTtl;
use verona_roles::config::{RolesConfigError, load_roles};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_types::{ModelId, PermissionMode, ProviderId, RoleId};

use crate::r#loop::LoopConfig;
use crate::roles::use_model_id;
use crate::session::{EventDraft, Session, SessionError};

/// Why a configuration snapshot could not be recorded or used.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The layer's values are invalid.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Role definitions or provider preferences are invalid.
    #[error(transparent)]
    Roles(#[from] RolesConfigError),
    /// The configuration could not be journaled.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// An immutable object could not be read.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// A configuration layer could not be serialized.
    #[error(transparent)]
    EncodeLayer(#[from] toml::ser::Error),
    /// A recorded TOML layer could not be decoded.
    #[error(transparent)]
    DecodeLayer(#[from] toml::de::Error),
    /// A referenced snapshot is malformed.
    #[error("could not decode configuration object {object}")]
    Decode {
        /// The object that could not be read.
        object: ObjectRef,
        /// The decoding error.
        source: serde_json::Error,
    },
    /// The recorded cache lifetime cannot be sent by the Messages adapter.
    #[error("prompt_cache.anthropic_ttl must be 5m or 1h")]
    InvalidCacheTtl,
    /// A recorded after-edit check is not a nonempty shell command.
    #[error("checks.after_edit must be a nonempty command string")]
    InvalidCheck,
    /// This engine cannot apply a newer client's control.
    #[error("unsupported session control")]
    UnsupportedControl,
    /// The session has no recorded loop settings.
    #[error("the session has no starting loop configuration")]
    MissingLoop,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "verona_settings", rename_all = "snake_case")]
enum Values {
    Loop {
        provider: ProviderId,
        // Boxed to keep the enum small; serde writes the same JSON.
        config: Box<LoopConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        catalog_ref: Option<ObjectRef>,
    },
    // Only effective, typed session settings go in the snapshot. TOML keeps
    // the configuration loader's value semantics.
    Layer {
        reset: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        workspace_trusted: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        checkout_check: bool,
        toml: String,
    },
    User {
        control: Control,
    },
    ChildRole {
        role: RoleId,
        overrides: BTreeMap<RoleId, ModelOverride>,
    },
}

impl Values {
    fn child_role(
        selection: &crate::api::ChildRole,
        inherited: &BTreeMap<RoleId, ModelOverride>,
    ) -> Self {
        let role = selection.role.clone();
        let mut overrides = inherited.clone();
        if let Some(pin) = &selection.model {
            overrides.insert(role.clone(), pin.clone());
        }
        Self::ChildRole { role, overrides }
    }
}

pub(crate) fn loop_catalog_ref(
    value: serde_json::Value,
) -> Result<Option<ObjectRef>, serde_json::Error> {
    if value
        .get("verona_settings")
        .and_then(serde_json::Value::as_str)
        == Some("loop")
        && let Values::Loop { catalog_ref, .. } = serde_json::from_value(value)?
    {
        return Ok(catalog_ref);
    }
    Ok(None)
}

/// A role's current model pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOverride {
    /// The registration key of the required provider.
    pub provider: ProviderId,
    /// The selected model id on that provider.
    pub model: ModelId,
    /// A reasoning effort explicitly chosen by the client.
    pub effort: Option<Effort>,
}

/// `control` with the id of the model that a client chose, if the client named
/// it by an alias of `catalog`.
pub(crate) fn with_model_id(mut control: Control, catalog: &Catalog) -> Control {
    if let Control::ModelOverride {
        provider, model, ..
    } = &mut control
    {
        use_model_id(catalog, provider, model);
    }
    control
}

/// Authority that supplied a recorded after-edit command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckAuthority {
    Host,
    Checkout,
}

/// Validate the effective budgets and question defaults from [`Config::host_settings`].
/// This needs no session and leaves the selection of journaled values to session setup.
///
/// # Errors
/// Returns the invalid key and its source location when available.
pub fn validate_host_controls(host: &Config) -> Result<(), ConfigError> {
    validate_budgets(host)?;
    validate_question_defaults(host)
}

/// Validate only the budgets, as [`validate_host_controls`] does.
///
/// # Errors
/// Returns the invalid key and its source location when available.
pub fn validate_budgets(host: &Config) -> Result<(), ConfigError> {
    host.section::<crate::budgets::Limits>(&BUDGETS).map(drop)
}

/// Validate only the question defaults, as [`validate_host_controls`] does.
///
/// # Errors
/// Returns the invalid key and its source location when available.
pub fn validate_question_defaults(host: &Config) -> Result<(), ConfigError> {
    host.section::<crate::questions::Settings>(&ASK_USER)
        .map(drop)
}

/// The lifetime in a value of `prompt_cache.anthropic_ttl`.
fn parse_cache_ttl(value: &toml::Value) -> Option<CacheTtl> {
    value
        .as_str()
        .and_then(verona_provider_anthropic::cache::ttl)
}

/// Read the configured lifetime of Anthropic cache writes. The default is five minutes.
///
/// # Errors
/// Returns an error for an unsupported value. It names the key and where it
/// is set.
pub fn anthropic_cache_ttl(config: &Config) -> Result<CacheTtl, ConfigError> {
    let key = PROMPT_CACHE.key(["anthropic_ttl"]);
    let Some(value) = config.get(&key) else {
        return Ok(CacheTtl::Default);
    };
    parse_cache_ttl(value).ok_or_else(|| config.invalid(key, "expected `5m` or `1h`"))
}

/// Read the lifetime of Anthropic cache writes that a session recorded.
pub(crate) fn recorded_cache_ttl(recorded: &toml::Table) -> Result<CacheTtl, SettingsError> {
    let key = PROMPT_CACHE.key(["anthropic_ttl"]);
    let Some(value) = key.lookup(recorded) else {
        return Ok(CacheTtl::Default);
    };
    parse_cache_ttl(value).ok_or(SettingsError::InvalidCacheTtl)
}

/// Session settings materialized from the reducer's configuration projection.
pub struct SessionSettings {
    pub(crate) role: RoleId,
    pub(crate) overrides: BTreeMap<RoleId, ModelOverride>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) ambient: toml::Table,
    pub(crate) catalog_ref: Option<ObjectRef>,
    startup: Option<(ProviderId, LoopConfig)>,
    mode_from_user: bool,
    has_config_snapshot: bool,
    pub(crate) workspace_trusted: bool,
    pub(crate) check_authority: CheckAuthority,
}

/// Leaves out the recorded configuration and the starting loop configuration,
/// whose request parameters can hold a token.
impl fmt::Debug for SessionSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSettings")
            .field("role", &self.role)
            .field("overrides", &self.overrides)
            .field("permission_mode", &self.permission_mode)
            .field("catalog_ref", &self.catalog_ref)
            .field("workspace_trusted", &self.workspace_trusted)
            .field("check_authority", &self.check_authority)
            .finish_non_exhaustive()
    }
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            role: RoleId::new("main"),
            overrides: BTreeMap::new(),
            permission_mode: PermissionMode::default(),
            ambient: toml::Table::new(),
            catalog_ref: None,
            startup: None,
            mode_from_user: false,
            has_config_snapshot: false,
            workspace_trusted: false,
            check_authority: CheckAuthority::Host,
        }
    }
}

impl SessionSettings {
    // Writers and historical readers must fold exactly the same recorded
    // inputs, including a child task only once it exists in this state (#673).
    pub(crate) fn recorded(
        state: &SessionState,
        store: &dyn ObjectStore,
    ) -> Result<Self, SettingsError> {
        let mut settings = Self::default();
        for layer in state.config.applied() {
            // The store also accepts plain resolved layer objects (spec 3.1).
            // Their fields merge in exactly the order recorded by the reducer.
            let object = layer.config.values_ref;
            let raw: serde_json::Value = read_stored_object(store, object)?;
            let decode = |source| SettingsError::Decode { object, source };
            if raw.get("verona_settings").is_some() {
                settings.apply(serde_json::from_value(raw).map_err(decode)?)?;
            } else {
                settings.apply_layer(&serde_json::from_value(raw).map_err(decode)?)?;
            }
        }
        // The initial task records the parent's authority even when the
        // child's original configuration was already more restrictive.
        if let Some(parent) = crate::api::recorded_child_ceiling(state, store)? {
            settings.permission_mode = settings.permission_mode.limited_by(parent);
            trust::limit_recorded_mode(&mut settings.ambient, parent)?;
        }
        Ok(settings)
    }

    fn apply(&mut self, values: Values) -> Result<(), SettingsError> {
        match values {
            Values::Loop {
                provider,
                config,
                catalog_ref,
            } => {
                self.startup = Some((provider, *config));
                self.catalog_ref = catalog_ref;
            }
            Values::Layer {
                reset,
                toml,
                workspace_trusted,
                checkout_check,
            } => {
                let values: toml::Table = toml::from_str(&toml)?;
                if reset {
                    self.workspace_trusted = workspace_trusted;
                    self.check_authority = CheckAuthority::Host;
                    self.ambient.clear();
                    if !self.mode_from_user {
                        self.permission_mode = PermissionMode::default();
                    }
                }
                if crate::checks::command(&values)?.is_some() {
                    self.check_authority = if checkout_check {
                        CheckAuthority::Checkout
                    } else {
                        CheckAuthority::Host
                    };
                }
                self.apply_layer(&values)?;
            }
            Values::ChildRole { role, overrides } => {
                self.role = role;
                self.overrides.extend(overrides);
            }
            Values::User { control } => match control {
                Control::Role { role } => self.role = role,
                Control::ModelOverride {
                    role,
                    provider,
                    model,
                    effort,
                } => {
                    self.overrides.insert(
                        role,
                        ModelOverride {
                            provider,
                            model,
                            effort,
                        },
                    );
                }
                Control::ClearModelOverride { role } => {
                    self.overrides.remove(&role);
                }
                Control::PermissionMode { mode } => {
                    self.permission_mode = mode.into();
                    self.mode_from_user = true;
                }
                _ => return Err(SettingsError::UnsupportedControl),
            },
        }
        Ok(())
    }

    /// These settings with what [`Session::inherit_child_role`] records.
    pub(crate) fn with_child_role(
        mut self,
        selection: &crate::api::ChildRole,
        inherited: &BTreeMap<RoleId, ModelOverride>,
    ) -> Result<Self, SettingsError> {
        self.apply(Values::child_role(selection, inherited))?;
        Ok(self)
    }

    fn apply_layer(&mut self, values: &toml::Table) -> Result<(), SettingsError> {
        if let Some(mode) = default_permission_mode_key().lookup(values) {
            let mode = parse_mode(mode)?;
            if !self.mode_from_user {
                self.permission_mode = mode;
            }
        }
        self.has_config_snapshot = true;
        merge(&mut self.ambient, values);
        Ok(())
    }

    /// The role selected for the main loop.
    #[must_use]
    pub fn role(&self) -> &RoleId {
        &self.role
    }

    /// Model pins, by role.
    #[must_use]
    pub fn overrides(&self) -> &BTreeMap<RoleId, ModelOverride> {
        &self.overrides
    }

    /// The current tool permission mode.
    #[must_use]
    pub fn permission_mode(&self) -> PermissionMode {
        self.permission_mode
    }

    /// Recorded configuration values from the layered loader.
    #[must_use]
    pub fn ambient(&self) -> &toml::Table {
        &self.ambient
    }

    /// Immutable, content-addressed model catalog used by this session.
    /// Sessions created before catalog versioning may lack this reference.
    #[must_use]
    pub fn catalog_ref(&self) -> Option<ObjectRef> {
        self.catalog_ref
    }

    /// The starting loop configuration observed when the session was created.
    ///
    /// # Errors
    ///
    /// Returns an error before the first loop settings were recorded.
    pub fn loop_config(&self) -> Result<&LoopConfig, SettingsError> {
        self.startup
            .as_ref()
            .map(|(_, config)| config)
            .ok_or(SettingsError::MissingLoop)
    }

    pub(crate) fn startup_provider(&self) -> Result<&ProviderId, SettingsError> {
        self.startup
            .as_ref()
            .map(|(provider, _)| provider)
            .ok_or(SettingsError::MissingLoop)
    }
}

fn parse_mode(value: &toml::Value) -> Result<PermissionMode, ConfigError> {
    value
        .clone()
        .try_into()
        .map_err(|err: toml::de::Error| ConfigError::Invalid {
            at: None,
            key: default_permission_mode_key(),
            message: err.to_string().into(),
            quotes_value: true,
        })
}

pub(crate) fn read_object<T: DeserializeOwned>(
    session: &Session,
    object: ObjectRef,
) -> Result<T, SettingsError> {
    read_stored_object(session.store(), object)
}

pub(crate) fn read_stored_object<T: DeserializeOwned>(
    store: &dyn ObjectStore,
    object: ObjectRef,
) -> Result<T, SettingsError> {
    let bytes = store.get(object.as_digest())?;
    serde_json::from_slice(&bytes.bytes).map_err(|source| SettingsError::Decode { object, source })
}

/// The engine's policies (spec 6.4 and 17). Older journals can have no
/// selection, so their approval and signal decisions still use these IDs.
/// Approval modes and grants are separate from these policy identities.
pub(crate) fn session_policies(state: &SessionState) -> &PolicySet {
    #[expect(
        clippy::expect_used,
        reason = "each literal policy name uses only a-z, '.', '-' and '_'"
    )]
    static DEFAULTS: LazyLock<PolicySet> = LazyLock::new(|| {
        let v1 = |name| PolicyId::new(name, 1).expect("valid built-in policy name");
        PolicySet {
            scope_regime: v1("hierarchical-goals"),
            approval: v1("scope.approval"),
            signal_resolution: v1("scope.nearest_receiver"),
            // Ordinary closures show the result, folds may select a trace.
            projection: v1("projection.default"),
            relief: verona_context::compaction::policy(),
            capability: v1("capability.default"),
        }
    });
    state.policies.as_ref().unwrap_or(&DEFAULTS)
}

impl Session {
    /// Materializes the reducer's settings in journal order, using only
    /// referenced objects. No files or environment variables are consulted.
    ///
    /// # Errors
    ///
    /// When a recorded object is missing or malformed.
    pub fn settings(&self) -> Result<SessionSettings, SettingsError> {
        SessionSettings::recorded(self.state(), self.store())
    }

    fn settings_draft(
        &self,
        values: &Values,
        layer: ConfigLayer,
        actor: ActorRef,
        locator: String,
    ) -> Result<EventDraft, SessionError> {
        let values_ref = self.put_json(values)?;
        Ok(EventDraft::new(
            self.next_id(),
            actor,
            Payload::ConfigApplied(ConfigApplied {
                layer,
                values_ref,
                source: Some(SourceRef::External {
                    locator,
                    digest: None,
                }),
            }),
        ))
    }

    pub(crate) fn initialize_settings(
        &mut self,
        provider: ProviderId,
        config: &LoopConfig,
        ambient: Option<&Config>,
        catalog_ref: Option<ObjectRef>,
    ) -> Result<(), SettingsError> {
        let existing = self.settings()?;
        let trusted = ambient.is_some_and(Config::workspace_trusted);
        let trust_changed = existing.has_config_snapshot && trusted != existing.workspace_trusted;
        let mut drafts = Vec::new();
        let first_start = existing.startup.is_none();
        if first_start {
            drafts.push(self.settings_draft(
                &Values::Loop {
                    provider,
                    config: Box::new(config.clone()),
                    catalog_ref,
                },
                ConfigLayer::Invocation,
                ActorRef::Harness,
                "loop setup".into(),
            )?);
        } else if !trust_changed {
            return Ok(());
        }
        if trust_changed {
            let (mut effective, checkout_check) = trust::refresh(existing.ambient, ambient)?;
            if let Some(parent) = crate::api::child_permission_ceiling(self)? {
                trust::limit_recorded_mode(&mut effective, parent)?;
            }
            drafts.push(self.settings_draft(
                &Values::Layer {
                    reset: true,
                    workspace_trusted: trusted,
                    checkout_check,
                    toml: toml::to_string(&effective)?,
                },
                ConfigLayer::Invocation,
                ActorRef::Harness,
                "checkout trust changed".into(),
            )?);
        } else if !existing.has_config_snapshot
            && let Some(ambient) = ambient
        {
            drafts.extend(self.config_drafts(ambient)?);
        }
        // Select once in the same append as the initial configuration.
        // A trust refresh or a loop attached to an existing epoch must
        // not backfill or replace earlier policies.
        if first_start && self.epoch().is_none() && self.state().policies.is_none() {
            drafts.push(EventDraft::new(
                self.next_id(),
                ActorRef::Harness,
                Payload::PolicySelected(session_policies(self.state()).clone()),
            ));
        }
        self.commit(drafts)?;
        Ok(())
    }

    /// Applies an explicit refresh of the session's roles, providers, permissions,
    /// budget limits and after-edit checks from the layered loader.
    /// Removed keys disappear with the previous snapshot. The source of each
    /// contribution is recorded with the values it supplied.
    ///
    /// # Errors
    ///
    /// Invalid configuration, an object-store error or a moved journal head
    /// leaves the session unchanged.
    pub fn apply_config(&mut self, config: &Config) -> Result<Vec<EventRef>, SettingsError> {
        let drafts = self.config_drafts(config)?;
        Ok(self.commit(drafts)?)
    }

    pub(crate) fn inherit_child_role(
        &mut self,
        selection: &crate::api::ChildRole,
        inherited: &BTreeMap<RoleId, ModelOverride>,
        cause: EventRef,
    ) -> Result<(), SettingsError> {
        let draft = self
            .settings_draft(
                &Values::child_role(selection, inherited),
                ConfigLayer::Invocation,
                ActorRef::Harness,
                "child role selection".into(),
            )?
            .caused_by(cause);
        self.commit(vec![draft])?;
        Ok(())
    }

    pub(crate) fn inherit_child_settings(
        &mut self,
        parent: PermissionMode,
        allowance: crate::budgets::Quota,
        cause: EventRef,
    ) -> Result<(), SettingsError> {
        let settings = self.settings()?;
        let mode = settings.permission_mode.limited_by(parent);
        let mut layer = toml::Table::new();
        if mode != settings.permission_mode {
            insert(
                &mut layer,
                default_permission_mode_key().segments(),
                toml::Value::try_from(mode)?,
            );
        }
        let limits = crate::budgets::Limits::parse(settings.ambient.get(BUDGETS.name))?;
        let quota = limits.session.tightened(allowance);
        if quota != limits.session {
            let mut budgets = toml::Table::new();
            budgets.insert("session".into(), toml::Value::try_from(quota)?);
            layer.insert(BUDGETS.name.into(), budgets.into());
        }
        if !layer.is_empty() {
            let draft = self
                .settings_draft(
                    &Values::Layer {
                        reset: false,
                        workspace_trusted: false,
                        checkout_check: false,
                        toml: toml::to_string(&layer)?,
                    },
                    ConfigLayer::Invocation,
                    ActorRef::Harness,
                    "parent session limits".into(),
                )?
                .caused_by(cause);
            self.commit(vec![draft])?;
        }
        Ok(())
    }

    fn config_drafts(&self, config: &Config) -> Result<Vec<EventDraft>, SettingsError> {
        // Validate the final values before selecting the contributing leaves.
        // This keeps credentials, unknown sections and shadowed values out
        // of the journal, including an overridden secret from a lower layer.
        load_roles(config)?;
        let layers = config.layers();
        let host = config.host_settings()?;
        let mut contributions = trust::policy(config, &host)?;
        validate_host_controls(&host)?;
        let budget = BUDGETS.path();
        let questions = ASK_USER.path();
        anthropic_cache_ttl(config)?;
        let cache_ttl = PROMPT_CACHE.key(["anthropic_ttl"]);
        let (roles, providers) = (ROLES.path(), PROVIDERS.path());
        let root = KeyPath::root();
        let effective = config.provenance_under(&root).filter(|(key, _)| {
            key.starts_with(&roles) || key.starts_with(&providers) || *key == &cache_ttl
        });
        for (key, provenance) in effective
            .chain(host.provenance_under(&budget))
            .chain(host.provenance_under(&questions))
        {
            trust::record_leaf(
                layers,
                &mut contributions,
                key,
                &provenance.effective,
                false,
            );
        }
        let mut drafts = Vec::new();
        for (layer, values) in layers.iter().zip(contributions) {
            if !values.is_empty() || drafts.is_empty() {
                drafts.push(self.layer_draft(
                    layer,
                    &Values::Layer {
                        reset: drafts.is_empty(),
                        workspace_trusted: config.workspace_trusted(),
                        checkout_check: values.contains_key(CHECKS.name)
                            && matches!(layer.layer(), Layer::Project | Layer::Local),
                        toml: toml::to_string(&values)?,
                    },
                )?);
            }
        }
        // A Config constructed with zero layers explicitly clears the snapshot.
        if drafts.is_empty() {
            drafts.push(self.layer_draft(
                &LayerData::defaults(toml::Table::new()),
                &Values::Layer {
                    reset: true,
                    workspace_trusted: config.workspace_trusted(),
                    checkout_check: false,
                    toml: String::new(),
                },
            )?);
        }
        Ok(drafts)
    }

    fn layer_draft(&self, layer: &LayerData, values: &Values) -> Result<EventDraft, SessionError> {
        let journal_layer = match layer.layer() {
            Layer::Default => ConfigLayer::Default,
            Layer::User => ConfigLayer::Global,
            Layer::Project | Layer::Personal | Layer::Local => ConfigLayer::Project,
            Layer::Env | Layer::Flags => ConfigLayer::Invocation,
        };
        let locator = match layer.origin() {
            Origin::File { path, .. } => path.display().to_string(),
            _ => layer.layer().name().to_owned(),
        };
        self.settings_draft(values, journal_layer, ActorRef::Harness, locator)
    }

    /// Commits a user's change to the role, model override, or permission
    /// mode. Later invocations observe it through the reducer.
    ///
    /// This records a model by the name that `control` has. The engine puts
    /// the model's id there first, if a client chose the model by an alias.
    ///
    /// # Errors
    ///
    /// When the control is unsupported or the event cannot be committed.
    pub fn set_control(&mut self, control: Control) -> Result<EventRef, SettingsError> {
        let draft = self.user_control_draft(control)?;
        Ok(self.commit(vec![draft])?[0])
    }

    // Plan approval (#205) needs the identical user action in the same
    // transaction as the successful operation and its model-visible result.
    pub(crate) fn user_control_draft(&self, control: Control) -> Result<EventDraft, SettingsError> {
        if !matches!(
            control,
            Control::Role { .. }
                | Control::ModelOverride { .. }
                | Control::ClearModelOverride { .. }
                | Control::PermissionMode { .. }
        ) {
            return Err(SettingsError::UnsupportedControl);
        }
        Ok(self.settings_draft(
            &Values::User { control },
            ConfigLayer::UserAction,
            ActorRef::User,
            "set_control".into(),
        )?)
    }
}

fn insert(table: &mut toml::Table, path: &[String], value: toml::Value) {
    if let Some((name, rest)) = path.split_first() {
        if rest.is_empty() {
            table.insert(name.clone(), value);
        } else if let Some(next) = table
            .entry(name.clone())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
        {
            insert(next, rest, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use verona_config::load::Loader;
    use verona_content::item::{Item, Role};
    use verona_model::id::SequentialIdGen;
    use verona_provider::adapter::Credentials;
    use verona_provider::request::SystemBlock;
    use verona_store::journal::SqliteJournal;
    use verona_store::objects::MemoryObjectStore;
    use verona_testkit::scripted::{ADAPTER_ID, Script, ScriptedProvider, Turn};
    use verona_tools::registry::ToolRegistry;

    use super::*;
    use crate::r#loop::{AgentLoop, LoopSetup};
    use crate::prepare::{FrozenModelConfig, ModelConfig, RequestPreamble};
    use crate::session::SessionEnv;
    use verona_types::ReasoningEffort;

    fn env() -> SessionEnv {
        SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().expect("journal")),
            Arc::new(MemoryObjectStore::new()),
        )
        .with_ids(Arc::new(SequentialIdGen::new()))
    }

    fn setup(provider: Arc<ScriptedProvider>, model: &str) -> LoopSetup {
        let mut preamble = RequestPreamble::default();
        preamble
            .base
            .system
            .push(SystemBlock::new("sys", format!("Starting {model}")));
        LoopSetup {
            adapter: provider,
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble,
            environment: None,
            config: LoopConfig::new(ModelConfig::new(model)).with_max_iterations(NonZeroUsize::MIN),
        }
    }

    fn config(mode: &str) -> Config {
        Loader::new()
            .flag(format!("permissions.default_mode={mode}"))
            .load()
            .expect("config")
    }

    fn selection_count(session: &Session) -> usize {
        session
            .env()
            .journal
            .read_events(&session.id(), verona_model::id::Seq::ZERO)
            .expect("session journal")
            .into_iter()
            .filter(|e| e.kind == verona_model::event::EventKind::PolicySelected)
            .count()
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(32))]

        #[test]
        fn first_start_selects_once_and_preserves_host_policy_versions(
            version in proptest::option::of(proptest::num::u32::ANY),
        ) {
            let env = env();
            let mut session = Session::create(env.clone()).unwrap();
            let mut expected = session_policies(session.state()).clone();
            if let Some(version) = version {
                expected.approval = PolicyId::new("host.reviewer", version).unwrap();
                expected.signal_resolution = PolicyId::new("host.resolve", version).unwrap();
                session.commit(vec![EventDraft::new(
                    session.next_id(),
                    ActorRef::Harness,
                    Payload::PolicySelected(expected.clone()),
                )]).unwrap();
            }
            let approval = session.state().controls.approval;
            let grants = session.state().grants.clone();
            let config = LoopConfig::new(ModelConfig::new("scripted"));
            session.initialize_settings(ADAPTER_ID.into(), &config, None, None).unwrap();
            let head = session.head();
            let mut cold = Session::open(env.clone(), session.id()).unwrap();
            cold.initialize_settings(ADAPTER_ID.into(), &config, None, None).unwrap();
            proptest::prop_assert_eq!(cold.head(), head);
            proptest::prop_assert_eq!(session_policies(cold.state()), &expected);
            proptest::prop_assert_eq!(&cold.state().policies, &Some(expected));
            proptest::prop_assert_eq!(cold.state().controls.approval, approval);
            proptest::prop_assert_eq!(&cold.state().grants, &grants);
            proptest::prop_assert_eq!(selection_count(&cold), 1);
        }
    }

    #[test]
    fn a_journal_without_policies_keeps_its_head_and_legacy_decision_ids() {
        let env = env();
        let mut old = Session::create(env.clone()).unwrap();
        let setup = setup(Arc::new(ScriptedProvider::new(Script::new())), "scripted");
        // An older engine wrote a loop snapshot and epoch without a selection.
        let draft = old
            .settings_draft(
                &Values::Loop {
                    provider: ADAPTER_ID.into(),
                    config: Box::new(setup.config.clone()),
                    catalog_ref: None,
                },
                ConfigLayer::Invocation,
                ActorRef::Harness,
                "loop setup".into(),
            )
            .unwrap();
        old.commit(vec![draft]).unwrap();
        old.start_epoch(&setup.preamble).unwrap();
        let cold = Session::open(env, old.id()).unwrap();
        assert_eq!(cold.state(), old.state());
        let resumed = AgentLoop::start(cold, setup).unwrap();
        assert_eq!(resumed.session().head(), old.head());
        let state = resumed.session().state();
        assert!(state.policies.is_none());
        assert_eq!(session_policies(state).approval.name(), "scope.approval");
        assert_eq!(
            session_policies(state).signal_resolution.name(),
            "scope.nearest_receiver"
        );
    }

    #[test]
    fn attaching_a_loop_to_an_existing_epoch_never_backfills_a_selection() {
        let env = env();
        let mut session = Session::create(env.clone()).unwrap();
        let setup = setup(Arc::new(ScriptedProvider::new(Script::new())), "scripted");
        // A library host can have an epoch but no loop configuration.
        let epoch = session.start_epoch(&setup.preamble).unwrap();
        let cold = Session::open(env.clone(), session.id()).unwrap();
        let attached = AgentLoop::start(cold, setup).unwrap();
        assert_eq!(attached.session().epoch(), Some(&epoch));
        assert!(attached.session().settings().unwrap().startup.is_some());
        let reopened = Session::open(env, session.id()).unwrap();
        assert_eq!(reopened.state(), attached.session().state());
        assert_eq!(selection_count(&reopened), 0);
    }

    #[test]
    fn resuming_after_a_trust_change_refreshes_execution_policy_and_preserves_other_settings() {
        let host = LayerData::from_toml(
            Layer::User,
            "host.toml",
            "[permissions]\nallow=['Read']\n[checks]\nafter_edit='printf private'\n[budgets.session]\ntokens=100\n[ask_user]\ndefault_option=2",
        )
        .unwrap();
        let project = LayerData::from_toml(Layer::Local,"project.toml", "[permissions]\ndefault_mode='bypass'\nallow=['Write']\nrules=[{effect='allow', tool={name='write'}}, {effect='deny', tool={name='stop'}}]\n[checks]\nafter_edit='printf checkout'\n[budgets.session]\ntokens=999\n[ask_user]\ndefault_option=4").unwrap();
        let mut config = Config::from_layers(
            verona_config::schema::Schema::builtin(),
            vec![host, project],
        )
        .unwrap();
        let mut session = Session::create(env()).unwrap();
        let setup = LoopConfig::new(ModelConfig::new("fixture"));
        for (approved, mode, check) in [
            (false, PermissionMode::Default, "printf private"),
            (true, PermissionMode::Bypass, "printf checkout"),
            (false, PermissionMode::Default, "printf private"),
        ] {
            config.set_workspace_trusted(approved);
            session
                .initialize_settings("fixture".into(), &setup, Some(&config), None)
                .unwrap();
            assert_eq!(selection_count(&session), 1);
            let state = session.settings().unwrap();
            assert_eq!(state.permission_mode, mode);
            assert_eq!(
                state.ambient["ask_user"]["default_option"].as_integer(),
                Some(2)
            );
            let permissions = &state.ambient["permissions"];
            assert_eq!(
                permissions["allow"][0].as_str(),
                Some(if approved { "Write" } else { "Read" })
            );
            let rules = permissions["rules"].as_array().unwrap();
            assert_eq!(rules.len(), if approved { 2 } else { 1 });
            assert_eq!(rules.last().unwrap()["effect"].as_str(), Some("deny"));
            assert_eq!(crate::checks::command(&state.ambient).unwrap(), Some(check));
            assert_eq!(
                state.ambient["budgets"]["session"]["tokens"].as_integer(),
                Some(100)
            );
            session = Session::open(session.env().clone(), session.id()).unwrap();
        }
    }

    #[test]
    fn debug_output_leaves_out_recorded_role_parameters() {
        let mut session = Session::create(env()).unwrap();
        let config = Loader::new()
            .flag("roles.main.params={token='sentinel'}")
            .load()
            .unwrap();
        let mut setup = LoopConfig::new(ModelConfig::new("fixture"));
        setup
            .model
            .extras
            .entry("fixture".into())
            .or_default()
            .insert("token".into(), "sentinel".into());
        session
            .initialize_settings("fixture".into(), &setup, Some(&config), None)
            .unwrap();
        let settings = session.settings().unwrap();
        assert_eq!(
            settings.ambient["roles"]["main"]["params"]["token"].as_str(),
            Some("sentinel")
        );
        assert_eq!(settings.loop_config().unwrap(), &setup);
        let shown = format!("{settings:?}\n{settings:#?}");
        assert!(shown.contains(r#"role: RoleId("main")"#), "{shown}");
        assert!(!shown.contains("sentinel"), "{shown}");
    }

    #[test]
    fn host_settings_diagnose_the_original_key_before_writing_a_layer() {
        let mut session = Session::create(env()).unwrap();
        let original = session.head();
        let user = |text| {
            let layer = LayerData::from_toml(Layer::User, "user.toml", text).unwrap();
            Config::from_layers(verona_config::schema::Schema::builtin(), vec![layer]).unwrap()
        };
        let cases = [
            ("[ask_user]\ntimeout_ms = 0", "ask_user.timeout_ms"),
            ("[ask_user]\ntimeout_ms = '30s'", "ask_user.timeout_ms"),
            ("[ask_user]\ndefault_option = 5", "ask_user.default_option"),
            (
                "[budgets.session]\ntokens = 'lots'",
                "budgets.session.tokens",
            ),
        ];
        let errors = cases.map(|(text, key)| {
            let config = user(text);
            let offline = validate_host_controls(&config.host_settings().unwrap()).expect_err(key);
            let err = session.apply_config(&config).expect_err(key);
            assert_eq!(err.to_string(), offline.to_string());
            assert_eq!(session.head(), original);
            (key, err)
        });
        for (key, err) in &errors {
            let message = err.to_string();
            assert!(
                matches!(err, SettingsError::Config(ConfigError::Invalid { .. }))
                    && message.starts_with("user.toml:2:1")
                    && message.contains(&format!("key `{key}`")),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn an_invalid_check_or_cache_lifetime_is_located_in_the_layer_that_supplies_it() {
        let mut session = Session::create(env()).unwrap();
        let config = |user: &str, project: &str| {
            let layer = |source, path, text| LayerData::from_toml(source, path, text).unwrap();
            Config::from_layers(
                verona_config::schema::Schema::builtin(),
                vec![
                    layer(Layer::User, "user.toml", user),
                    layer(Layer::Project, "project.toml", project),
                ],
            )
            .unwrap()
        };
        let check = "expected a nonempty command string";
        let host = "# Host\nchecks.after_edit=' '";
        for (user, project, trusted, expected) in [
            // An untrusted checkout has no say in what starts a process.
            ("", "checks.after_edit=0", false, None),
            (
                "",
                "checks.after_edit=0",
                true,
                Some(format!(
                    "project.toml:1:8 (project layer): key `checks.after_edit`: {check}"
                )),
            ),
            (
                host,
                "checks.after_edit=0",
                false,
                Some(format!(
                    "user.toml:2:8 (user layer): key `checks.after_edit`: {check}"
                )),
            ),
            (host, "checks.after_edit='true'", true, None),
            (
                "prompt_cache.anthropic_ttl='2h'",
                "",
                false,
                Some(
                    "user.toml:1:14 (user layer): key `prompt_cache.anthropic_ttl`: \
                     expected `5m` or `1h`"
                        .into(),
                ),
            ),
        ] {
            let mut config = config(user, project);
            config.set_workspace_trusted(trusted);
            let error = session.apply_config(&config).err();
            assert_eq!(error.map(|error| error.to_string()), expected, "{project}");
        }
    }

    #[test]
    fn host_settings_keep_default_values_out_of_the_recorded_layer() {
        let mut session = Session::create(env()).unwrap();
        let layer =
            LayerData::from_toml(Layer::User, "user.toml", "[ask_user]\n[budgets]").unwrap();
        let config =
            Config::from_layers(verona_config::schema::Schema::builtin(), vec![layer]).unwrap();
        assert_eq!(session.apply_config(&config).unwrap().len(), 1);
        let layer = session.state().config.applied().next().unwrap();
        assert_eq!(layer.config.layer, ConfigLayer::Global);
        let object = session
            .store()
            .get(layer.config.values_ref.as_digest())
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&object.bytes).unwrap(),
            r#"{"verona_settings":"layer","reset":true,"toml":"[ask_user]\n\n[budgets]\n"}"#
        );
        let reopened = Session::open(session.env().clone(), session.id()).unwrap();
        assert_eq!(reopened.state(), session.state());
    }

    #[test]
    fn a_child_records_only_its_parents_lower_mode() {
        let mut session = Session::create(env()).unwrap();
        let cause = session.apply_config(&config("bypass")).unwrap()[0];
        session
            .inherit_child_settings(
                PermissionMode::Plan,
                crate::budgets::Quota::default(),
                cause,
            )
            .unwrap();
        let layer = session.state().config.applied().last().unwrap();
        let object = session
            .store()
            .get(layer.config.values_ref.as_digest())
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&object.bytes).unwrap(),
            r#"{"verona_settings":"layer","reset":false,"toml":"[permissions]\ndefault_mode = \"plan\"\n"}"#
        );
        assert_eq!(
            session.settings().unwrap().permission_mode,
            PermissionMode::Plan
        );
    }

    #[test]
    fn budgets_preserve_host_ceilings_and_reject_invalid_values_before_commit() {
        let host = LayerData::from_toml(
            Layer::User,
            "user.toml",
            "[budgets.session]\ncost_microusd=100",
        )
        .unwrap();
        let checkout = LayerData::from_toml(
            Layer::Project,
            "project.toml",
            "[budgets.session]\ncost_microusd=999999\ntokens=10",
        )
        .unwrap();
        let config = Config::from_layers(
            verona_config::schema::Schema::builtin(),
            vec![host, checkout],
        )
        .unwrap();
        let mut session = Session::create(env()).unwrap();
        session.apply_config(&config).unwrap();
        let settings = session.settings().unwrap();
        let limits = crate::budgets::Limits::parse(settings.ambient.get("budgets")).unwrap();
        assert_eq!(
            limits.session.cost_microusd,
            Some(verona_types::MicroUsd::new(100))
        );
        assert_eq!(limits.session.tokens, None);
        let head = session.head();
        for bad in ["budgets.session.tokens=-1", "budgets.scope.unknown=10"] {
            let config = Loader::new().flag(bad).load().unwrap();
            assert!(session.apply_config(&config).is_err());
            assert_eq!(session.head(), head);
        }
    }

    #[test]
    fn resuming_restores_the_recorded_catalog_despite_host_changes() {
        use crate::roles::RoleProviders;
        use verona_catalog::snapshot::from_models_dev_value;
        let catalog = |price| {
            from_models_dev_value(serde_json::json!({
            "fixture":{"models":{"a":{"limit":{"context":100,"output":10},"cost":{"input":price,"output":2}}}}
        }), None).unwrap()
        };
        let env = env();
        let session = Session::create(env.clone()).unwrap();
        let id = session.id();
        let setup = setup(Arc::new(ScriptedProvider::new(Script::new())), "a");
        let first = AgentLoop::start_with_providers(
            session,
            setup.clone(),
            None,
            RoleProviders::new(catalog(1)),
        )
        .unwrap();
        let reference = first.session().settings().unwrap().catalog_ref.unwrap();
        assert_eq!(reference, ObjectRef::of(&catalog(1).freeze().unwrap()));
        drop(first);
        let reopened = Session::open(env, id).unwrap();
        let head = reopened.head();
        let resumed = AgentLoop::start_with_providers(
            reopened,
            setup,
            None,
            RoleProviders::new(catalog(100)),
        )
        .unwrap();
        assert_eq!(&*resumed.providers.catalog, &catalog(1));
        assert_eq!(resumed.session().head(), head);
        assert_eq!(
            resumed.session().settings().unwrap().catalog_ref,
            Some(reference)
        );
    }

    #[test]
    fn resuming_rebuilds_bound_adapters_for_the_recorded_catalog() {
        use crate::roles::RoleProviders;
        use verona_catalog::snapshot::from_models_dev_value;
        use verona_provider::adapter::{AdapterInfo, ProviderAdapter};
        let catalog = |price| {
            from_models_dev_value(serde_json::json!({
            "fixture":{"models":{"a":{"limit":{"context":100,"output":10},"cost":{"input":price,"output":2}}}}
        }), None).unwrap()
        };
        let scripted = |id: &str| -> Arc<dyn ProviderAdapter> {
            Arc::new(ScriptedProvider::new(
                Script::new().adapter_info(AdapterInfo::new(id, "test")),
            ))
        };
        let env = env();
        let session = Session::create(env.clone()).unwrap();
        let id = session.id();
        let setup = setup(Arc::new(ScriptedProvider::new(Script::new())), "a");
        let first = AgentLoop::start_with_providers(
            session,
            setup.clone(),
            None,
            RoleProviders::new(catalog(1)),
        )
        .unwrap();
        drop(first);
        // A server registers its transports once, against its own catalog.
        let mut providers = RoleProviders::new(catalog(100));
        providers.register("fixture", scripted("startup"), Credentials::None);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        providers.bind_catalog("fixture", {
            let seen = Arc::clone(&seen);
            move |catalog| {
                seen.lock().unwrap().push(catalog);
                scripted("rebuilt")
            }
        });
        let resumed = AgentLoop::start_with_providers(
            Session::open(env, id).unwrap(),
            setup,
            None,
            providers,
        )
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(&*seen[0], &catalog(1));
        let transport = resumed.providers.get(&"fixture".into()).unwrap();
        assert_eq!(transport.adapter.info().id.as_str(), "rebuilt");
    }

    #[tokio::test]
    async fn replay_uses_recorded_inputs_even_when_the_environment_changes() {
        let env = env();
        let session = Session::create(env.clone()).expect("session");
        let id = session.id();
        let provider = Arc::new(ScriptedProvider::new(
            Script::new()
                .turn(Turn::new().text("first"))
                .turn(Turn::new().text("second"))
                .turn(Turn::new().text("third")),
        ));
        let mut agent = AgentLoop::start_configured(
            session,
            setup(Arc::clone(&provider), "original"),
            Some(&config("plan")),
        )
        .expect("start");
        agent
            .submit(&Item::text(Role::User, "one"))
            .expect("submit");
        let first = agent.run().await.expect("run").invocations[0];
        let initial = agent
            .session()
            .state()
            .invocations
            .get(first)
            .expect("record")
            .input
            .clone();
        let head = agent.session().head();
        let original = agent.into_session();

        let reopened = Session::open(env, id).expect("replay");
        assert_eq!(reopened.state(), original.state());
        let mut next_setup = setup(Arc::clone(&provider), "ambient");
        next_setup.config.max_iterations = NonZeroUsize::MAX;
        let mut agent = AgentLoop::start_configured(reopened, next_setup, Some(&config("bypass")))
            .expect("resume");
        assert_eq!(agent.session().head(), head);
        let settings = agent.session().settings().expect("settings");
        assert_eq!(
            settings.loop_config().expect("config").max_iterations,
            NonZeroUsize::MIN
        );
        assert_eq!(settings.permission_mode, PermissionMode::Plan);
        agent
            .session_mut()
            .set_control(Control::ModelOverride {
                role: "reviewer".into(),
                provider: ADAPTER_ID.into(),
                model: "alternate".into(),
                effort: Some(Effort::High),
            })
            .expect("pin model");
        let settings = agent.session().settings().expect("settings");
        assert_eq!(settings.role.as_str(), "main");
        assert_eq!(settings.overrides["reviewer"].model.as_str(), "alternate");
        let change = agent
            .session_mut()
            .set_control(Control::Role {
                role: "reviewer".into(),
            })
            .expect("select role");
        agent
            .submit(&Item::text(Role::User, "two"))
            .expect("submit");
        let second = agent.run().await.expect("run").invocations[0];
        let requests = provider.canonical_requests();
        assert_eq!(requests[0].model.as_str(), "original");
        assert_eq!(requests[1].model.as_str(), "alternate");
        assert_eq!(
            requests[1].reasoning.expect("reasoning").effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(requests[0].preamble, requests[1].preamble);

        let records = &agent.session().state().invocations;
        assert_eq!(records.get(first).expect("first").input, initial);
        let old: FrozenModelConfig =
            read_object(agent.session(), initial.model_config_ref).expect("frozen config");
        assert_eq!(old.config.model.as_str(), "original");
        assert_ne!(initial.control_revision_ref, change);
        assert_eq!(
            records
                .get(second)
                .expect("second")
                .input
                .control_revision_ref,
            change
        );

        verify_clear_and_replay(&mut agent, &provider).await;
    }

    async fn verify_clear_and_replay(agent: &mut AgentLoop, provider: &ScriptedProvider) {
        agent
            .session_mut()
            .set_control(Control::ClearModelOverride {
                role: "reviewer".into(),
            })
            .expect("clear pin");
        agent
            .submit(&Item::text(Role::User, "three"))
            .expect("submit");
        agent
            .run()
            .await
            .expect("unpinned role uses its default preference");
        assert_eq!(provider.canonical_requests()[2].model.as_str(), "original");
        let replayed =
            Session::open(agent.session().env().clone(), agent.session().id()).expect("reopen");
        let settings = replayed.settings().expect("load controls");
        assert_eq!(settings.role.as_str(), "reviewer");
        assert!(settings.overrides.is_empty());
        assert_eq!(
            settings.loop_config().expect("config").model.model.as_str(),
            "original"
        );
        assert_eq!(replayed.state(), agent.session().state());
    }

    #[test]
    fn a_checkout_cannot_opt_in_to_a_command_or_override_a_host_check() {
        use verona_config::schema::Schema;
        let layer = |source: Layer, value: &str| {
            LayerData::from_toml(
                source,
                "config.toml",
                &format!("[checks]\nafter_edit={value}"),
            )
            .unwrap()
        };
        let mut session = Session::create(env()).unwrap();
        let config = |layers| Config::from_layers(Schema::builtin(), layers).unwrap();
        let project = layer(Layer::Project, "'cargo check -p local'");
        session
            .apply_config(&config(vec![project.clone()]))
            .unwrap();
        assert_eq!(
            crate::checks::command(&session.settings().unwrap().ambient).unwrap(),
            None
        );
        let user = layer(Layer::User, "'cargo test'");
        session
            .apply_config(&config(vec![
                user,
                project,
                layer(Layer::Local, "'cargo check'"),
            ]))
            .unwrap();
        assert_eq!(
            crate::checks::command(&session.settings().unwrap().ambient).unwrap(),
            Some("cargo test")
        );
        let before = session.head();
        assert!(
            session
                .apply_config(&config(vec![layer(Layer::Personal, "0")]))
                .is_err()
        );
        assert_eq!(before, session.head());
    }

    #[test]
    fn explicit_refresh_records_sources_omits_credentials_and_removes_deleted_keys() {
        let mut session = Session::create(env()).expect("session");
        let loaded = Loader::new()
            .defaults(toml::toml! { [providers.scripted.default] model = "base" })
            .env([("VERONA_CREDENTIALS__KEY", "private-value")])
            .flags([
                "providers.scripted.default.model=effective",
                "permissions.default_mode=plan",
                "permissions.rules.deny=['delete']",
                "providers.scripted.default.params.threshold=inf",
            ])
            .load()
            .expect("loaded");
        let applied = session.apply_config(&loaded).expect("record");
        let layers: Vec<_> = session.state().config.applied().collect();
        assert_eq!(layers.len(), applied.len());
        assert_eq!(
            layers.last().expect("flags").config.layer,
            ConfigLayer::Invocation
        );
        for layer in &layers {
            let object = session
                .store()
                .get(layer.config.values_ref.as_digest())
                .expect("object");
            let text = std::str::from_utf8(&object.bytes).expect("UTF-8");
            assert!(!text.contains("private-value"));
            assert!(!text.contains("base"));
            assert!(layer.config.source.is_some());
        }
        let settings = session.settings().expect("settings");
        assert_eq!(
            settings.ambient["providers"]["scripted"]["default"]["model"].as_str(),
            Some("effective")
        );
        assert_eq!(settings.permission_mode, PermissionMode::Plan);
        assert_eq!(
            settings.ambient["permissions"]["rules"]["deny"][0].as_str(),
            Some("delete")
        );
        assert_eq!(
            settings.ambient["providers"]["scripted"]["default"]["params"]["threshold"].as_float(),
            Some(f64::INFINITY)
        );

        let before = session.state().clone();
        let invalid = Loader::new()
            .flag("permissions.default_mode=unknown")
            .load()
            .expect("raw");
        assert_eq!(
            session.apply_config(&invalid).unwrap_err().to_string(),
            "command-line overrides (flags layer): key `permissions.default_mode`: \
             expected one of `plan`, `default`, `accept-edits`, `bypass`"
        );
        assert_eq!(session.state(), &before);
        session
            .apply_config(&config("accept-edits"))
            .expect("refresh");
        let settings = session.settings().expect("settings");
        assert!(!settings.ambient.contains_key("providers"));
        assert_eq!(settings.permission_mode, PermissionMode::AcceptEdits);
    }

    #[test]
    fn initial_controls_do_not_suppress_the_configuration_snapshot() {
        for starting_mode in [None, Some(PermissionMode::Plan)] {
            let mut session = Session::create(env()).expect("session");
            session
                .set_control(Control::Role {
                    role: "reviewer".into(),
                })
                .expect("initial role");
            if let Some(mode) = starting_mode {
                session
                    .set_control(Control::PermissionMode { mode: mode.into() })
                    .expect("initial permission mode");
            }
            let config = Loader::new()
                .flags([
                    "permissions.default_mode=bypass",
                    "providers.scripted.default.model=test-model",
                ])
                .load()
                .expect("config");
            let agent = AgentLoop::start_configured(
                session,
                setup(Arc::new(ScriptedProvider::new(Script::new())), "scripted"),
                Some(&config),
            )
            .expect("start");
            let settings = agent.session().settings().expect("settings");
            assert_eq!(settings.role.as_str(), "reviewer");
            assert_eq!(
                settings.permission_mode,
                starting_mode.unwrap_or(PermissionMode::Bypass)
            );
            assert_eq!(
                settings.ambient["providers"]["scripted"]["default"]["model"].as_str(),
                Some("test-model")
            );
            assert_eq!(
                settings.ambient["permissions"]["default_mode"].as_str(),
                Some("bypass")
            );
            let reopened =
                Session::open(agent.session().env().clone(), agent.session().id()).expect("replay");
            assert_eq!(
                reopened
                    .settings()
                    .expect("replayed settings")
                    .permission_mode,
                settings.permission_mode
            );
        }
    }

    #[test]
    fn starting_a_store_created_session_preserves_its_existing_configuration() {
        let mut session = Session::create(env()).expect("session");
        let initial = serde_json::json!({ "permissions": { "default_mode": "plan" }, "kind": "ordinary setting" });
        let values_ref = session.put_json(&initial).expect("store values");
        session
            .commit(vec![EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::ConfigApplied(ConfigApplied {
                    layer: ConfigLayer::Project,
                    values_ref,
                    source: None,
                }),
            )])
            .expect("config applied");
        let agent = AgentLoop::start_configured(
            session,
            setup(Arc::new(ScriptedProvider::new(Script::new())), "scripted"),
            Some(&config("bypass")),
        )
        .expect("start");
        let settings = agent.session().settings().expect("settings");
        assert_eq!(settings.permission_mode, PermissionMode::Plan);
        assert_eq!(settings.ambient["kind"].as_str(), Some("ordinary setting"));
    }

    #[test]
    fn stale_writer_cannot_apply_a_control_until_it_catches_up() {
        let mut session = Session::create(env()).expect("session");
        let mut stale = Session::open(session.env().clone(), session.id()).expect("open");
        session
            .set_control(Control::PermissionMode {
                mode: PermissionMode::Plan.into(),
            })
            .expect("change mode");
        let before = stale.state().clone();
        let setup = LoopConfig::new(ModelConfig::new("fixture"));
        assert!(matches!(
            stale.initialize_settings(ADAPTER_ID.into(), &setup, None, None),
            Err(SettingsError::Session(SessionError::HeadMoved { .. }))
        ));
        assert_eq!(selection_count(&session), 0);
        assert!(matches!(
            stale.set_control(Control::PermissionMode {
                mode: PermissionMode::Bypass.into()
            }),
            Err(SettingsError::Session(SessionError::HeadMoved { .. }))
        ));
        assert_eq!(stale.state(), &before);
        stale.catch_up().expect("catch up");
        assert_eq!(
            stale.settings().expect("settings").permission_mode,
            PermissionMode::Plan
        );
        assert_eq!(session.state(), stale.state());
        session
            .apply_config(&Loader::new().load().expect("empty refresh"))
            .expect("refresh unrelated settings");
        assert_eq!(
            session.settings().expect("settings").permission_mode,
            PermissionMode::Plan
        );
    }
}
