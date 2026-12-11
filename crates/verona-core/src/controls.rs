//! Journaled configuration and session controls. Owned by #108.
//!
//! The reducer retains each `config.applied` in journal order. Its immutable
//! object contains the values the engine observed. Reading these objects is
//! enough to run with the same configuration after reopening the session.
//! Credentials stay with the transport.
//!
//! A user setting is a `user_action` layer (spec 3.1). Each invocation
//! observes the controls when its input is prepared. Changing a setting
//! after that boundary leaves the frozen request intact.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use verona_config::layer::{KeyPath, Layer, LayerData, Origin};
use verona_config::load::{Config, ConfigError, merge};
use verona_model::apply::Payload;
use verona_model::control::{ConfigApplied, ConfigLayer};
use verona_model::id::ObjectRef;
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_protocol::command::{Control, Effort, PermissionMode};
use verona_provider::request::ReasoningEffort;
use verona_roles::config::{RolesConfigError, load_roles};
use verona_store::objects::{Digest, ObjectError};

use crate::r#loop::LoopConfig;
use crate::prepare::ModelConfig;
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
    #[error("could not decode configuration object {object}: {source}")]
    Decode {
        /// The object that could not be read.
        object: ObjectRef,
        /// The decoding error.
        source: serde_json::Error,
    },
    /// This engine cannot apply a newer client's control.
    #[error("unsupported session control")]
    UnsupportedControl,
    /// The session has no recorded loop settings.
    #[error("the session has no starting loop configuration")]
    MissingLoop,
    /// The active role selects a provider the single-adapter loop does not own.
    #[error("session requires provider {required}, but the available adapter is {available}")]
    Provider {
        /// The selected provider.
        required: String,
        /// The available adapter.
        available: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "verona_settings", rename_all = "snake_case")]
enum Values {
    Loop {
        provider: String,
        config: LoopConfig,
    },
    // Only effective, typed session settings go in the snapshot. TOML keeps
    // the configuration loader's value semantics.
    Layer {
        reset: bool,
        toml: String,
    },
    User {
        control: Control,
    },
}

/// A role's current model pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOverride {
    /// The required adapter.
    pub provider: String,
    /// The selected model on that adapter.
    pub model: String,
    /// A reasoning effort explicitly chosen by the client.
    pub effort: Option<Effort>,
}

/// Session settings materialized from the reducer's configuration projection.
#[derive(Debug)]
pub struct SessionSettings {
    /// The role selected for the main loop.
    pub role: String,
    /// Model pins, by role.
    pub overrides: BTreeMap<String, ModelOverride>,
    /// The current tool permission mode.
    pub permission_mode: PermissionMode,
    /// Recorded configuration values from the layered loader.
    pub ambient: toml::Table,
    startup: Option<(String, LoopConfig)>,
    mode_from_user: bool,
    has_config_snapshot: bool,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            role: "main".into(),
            overrides: BTreeMap::new(),
            permission_mode: PermissionMode::default(),
            ambient: toml::Table::new(),
            startup: None,
            mode_from_user: false,
            has_config_snapshot: false,
        }
    }
}

impl SessionSettings {
    fn apply(&mut self, values: Values) -> Result<(), SettingsError> {
        match values {
            Values::Loop { provider, config } => self.startup = Some((provider, config)),
            Values::Layer { reset, toml } => {
                let values: toml::Table = toml::from_str(&toml)?;
                if reset {
                    self.ambient.clear();
                    if !self.mode_from_user {
                        self.permission_mode = PermissionMode::default();
                    }
                }
                self.apply_layer(&values)?;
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
                    self.permission_mode = mode;
                    self.mode_from_user = true;
                }
                _ => return Err(SettingsError::UnsupportedControl),
            },
        }
        Ok(())
    }

    fn apply_layer(&mut self, values: &toml::Table) -> Result<(), SettingsError> {
        if let Some(mode) = values
            .get("permissions")
            .and_then(|p| p.get("default_mode"))
        {
            let mode = parse_mode(mode)?;
            if !self.mode_from_user {
                self.permission_mode = mode;
            }
        }
        self.has_config_snapshot = true;
        merge(&mut self.ambient, values);
        Ok(())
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

    pub(crate) fn model(&self, adapter: &str) -> Result<ModelConfig, SettingsError> {
        let (provider, base) = self.startup.as_ref().ok_or(SettingsError::MissingLoop)?;
        let selection = self.overrides.get(&self.role);
        let required = selection.map_or(provider.as_str(), |pin| &pin.provider);
        if required != adapter {
            return Err(SettingsError::Provider {
                required: required.into(),
                available: adapter.into(),
            });
        }
        let mut model = base.model.clone();
        if let Some(pin) = selection {
            model.model = pin.model.clone().into();
            if let Some(effort) = pin.effort {
                model.reasoning.get_or_insert_with(Default::default).effort = Some(match effort {
                    Effort::None => ReasoningEffort::None,
                    Effort::Minimal => ReasoningEffort::Minimal,
                    Effort::Low => ReasoningEffort::Low,
                    Effort::Medium => ReasoningEffort::Medium,
                    Effort::High => ReasoningEffort::High,
                    Effort::Xhigh => ReasoningEffort::Xhigh,
                    Effort::Max => ReasoningEffort::Max,
                });
            }
        }
        Ok(model)
    }
}

fn parse_mode(value: &toml::Value) -> Result<PermissionMode, ConfigError> {
    value
        .clone()
        .try_into()
        .map_err(|err: toml::de::Error| ConfigError::Invalid {
            at: None,
            key: KeyPath::new(["permissions", "default_mode"]),
            message: err.to_string(),
        })
}

pub(crate) fn read_object<T: DeserializeOwned>(
    session: &Session,
    object: ObjectRef,
) -> Result<T, SettingsError> {
    let bytes = session.store().get(&Digest::from_bytes(*object.digest()))?;
    serde_json::from_slice(&bytes.bytes).map_err(|source| SettingsError::Decode { object, source })
}

impl Session {
    /// Materializes the reducer's settings in journal order, using only
    /// referenced objects. No files or environment variables are consulted.
    ///
    /// # Errors
    ///
    /// When a recorded object is missing or malformed.
    pub fn settings(&self) -> Result<SessionSettings, SettingsError> {
        let mut settings = SessionSettings::default();
        for layer in self.state().config.applied() {
            // The store also accepts plain resolved layer objects (spec 3.1).
            // Their fields merge in exactly the order recorded by the reducer.
            let object = layer.config.values_ref;
            let raw: serde_json::Value = read_object(self, object)?;
            let decode = |source| SettingsError::Decode { object, source };
            if raw.get("verona_settings").is_some() {
                settings.apply(serde_json::from_value(raw).map_err(decode)?)?;
            } else {
                settings.apply_layer(&serde_json::from_value(raw).map_err(decode)?)?;
            }
        }
        Ok(settings)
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
        provider: String,
        config: &LoopConfig,
        ambient: Option<&Config>,
    ) -> Result<(), SettingsError> {
        let existing = self.settings()?;
        if existing.startup.is_some() {
            return Ok(());
        }
        let mut drafts = vec![self.settings_draft(
            &Values::Loop {
                provider,
                config: config.clone(),
            },
            ConfigLayer::Invocation,
            ActorRef::Harness,
            "loop setup".into(),
        )?];
        if !existing.has_config_snapshot
            && let Some(ambient) = ambient
        {
            drafts.extend(self.config_drafts(ambient)?);
        }
        self.commit(drafts)?;
        Ok(())
    }

    /// Applies an explicit refresh of the session's `roles`, `providers`
    /// and `permissions` sections from the layered loader.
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

    fn config_drafts(&self, config: &Config) -> Result<Vec<EventDraft>, SettingsError> {
        // Validate the final values before selecting the contributing leaves.
        // This keeps credentials, unknown sections and shadowed values out
        // of the journal, including an overridden secret from a lower layer.
        load_roles(config)?;
        let mode_path = KeyPath::new(["permissions", "default_mode"]);
        if let Some(value) = config.get(&mode_path) {
            parse_mode(value)?;
        }
        let layers = config.layers();
        let mut contributions = vec![toml::Table::new(); layers.len()];
        for (key, provenance) in config.provenance_under(&KeyPath::root()) {
            if !matches!(
                key.segments().first().map(String::as_str),
                Some("roles" | "providers" | "permissions")
            ) {
                continue;
            }
            // Repeated applications can have the same layer and origin.
            // Only the last contributor owns the winning value.
            if let Some((index, value)) =
                layers.iter().enumerate().rev().find_map(|(index, layer)| {
                    let value = key.lookup(layer.values())?;
                    (layer.source_of(key) == provenance.effective).then_some((index, value))
                })
            {
                insert(&mut contributions[index], key.segments(), value.clone());
            }
        }
        let mut drafts = Vec::new();
        for (layer, values) in layers.iter().zip(contributions) {
            if !values.is_empty() || drafts.is_empty() {
                drafts.push(self.layer_draft(
                    layer,
                    &Values::Layer {
                        reset: drafts.is_empty(),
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
    /// # Errors
    ///
    /// When the control is unsupported or the event cannot be committed.
    pub fn set_control(&mut self, control: Control) -> Result<EventRef, SettingsError> {
        if !matches!(
            control,
            Control::Role { .. }
                | Control::ModelOverride { .. }
                | Control::ClearModelOverride { .. }
                | Control::PermissionMode { .. }
        ) {
            return Err(SettingsError::UnsupportedControl);
        }
        let draft = self.settings_draft(
            &Values::User { control },
            ConfigLayer::UserAction,
            ActorRef::User,
            "set_control".into(),
        )?;
        Ok(self.commit(vec![draft])?[0])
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
    use crate::prepare::{FrozenModelConfig, RequestPreamble};
    use crate::session::SessionEnv;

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
            .0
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

    #[tokio::test]
    async fn replay_uses_recorded_inputs_even_when_the_environment_changes() {
        let env = env();
        let session = Session::create(env.clone()).expect("session");
        let id = session.id();
        let provider = Arc::new(ScriptedProvider::new(
            Script::new()
                .turn(Turn::new().text("first"))
                .turn(Turn::new().text("second")),
        ));
        let mut agent = AgentLoop::start_configured(
            session,
            setup(provider.clone(), "original"),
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
        let mut next_setup = setup(provider.clone(), "ambient");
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
        assert_eq!(
            agent
                .session()
                .settings()
                .expect("settings")
                .model(ADAPTER_ID)
                .expect("model")
                .model
                .as_str(),
            "original"
        );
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

        verify_clear_and_replay(agent);
    }

    fn verify_clear_and_replay(mut agent: AgentLoop) {
        agent
            .session_mut()
            .set_control(Control::ClearModelOverride {
                role: "reviewer".into(),
            })
            .expect("clear pin");
        let replayed =
            Session::open(agent.session().env().clone(), agent.session().id()).expect("reopen");
        let settings = replayed.settings().expect("load controls");
        assert_eq!(settings.role, "reviewer");
        assert!(settings.overrides.is_empty());
        assert_eq!(
            settings.model(ADAPTER_ID).expect("model").model.as_str(),
            "original"
        );
        assert_eq!(replayed.state(), agent.session().state());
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
                .get(&Digest::from_bytes(*layer.config.values_ref.digest()))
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
        assert!(session.apply_config(&invalid).is_err());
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
                    .set_control(Control::PermissionMode { mode })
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
            assert_eq!(settings.role, "reviewer");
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
                mode: PermissionMode::Plan,
            })
            .expect("change mode");
        let before = stale.state().clone();
        assert!(matches!(
            stale.set_control(Control::PermissionMode {
                mode: PermissionMode::Bypass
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
