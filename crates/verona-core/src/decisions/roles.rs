//! Resolve host decision roles and freeze their choices before dispatch (#268).

mod language;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use verona_catalog::model::ModelKind;
use verona_config::{load::Config, schema::DECISION};
use verona_decision::{
    eval::run::Status,
    mode::{DecisionMode, DecisionPointKey},
    question::DecisionQuestion,
};
use verona_roles::{
    config::load_roles,
    resolve::{
        Availability, ModelCatalog, ModelInfo, ProviderAvailability, Resolver, ResolverInput, Trace,
    },
};
use verona_types::{ModelId, ProviderId, RoleId};

use super::{Backend, ConsultationError, Context, Point, Purpose, Registry, Subject};
use crate::{roles::RoleProviders, session::Session};

pub use language::LanguageRequest;

/// This point always leaves the existing permission path in charge.
pub const APPROVAL_ASSESSMENT: DecisionPointKey =
    DecisionPointKey::from_static("approval_assessment");

/// How the requested role in [`Point`] was resolved at preparation time.
/// The requested model is recorded in [`super::Request::model`]. The trace
/// explains every provider skip and fallback without credential values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "resolution", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoleResolution {
    /// The resolver selected a transport. Dispatch can still fail.
    Selected {
        /// The role whose preference supplied the model.
        served_by: RoleId,
        /// Registered provider holding the host's credentials.
        provider: ProviderId,
        /// Exact backend name or language adapter ID.
        backend: String,
        /// Ordered reasons, including any role fallback.
        trace: Trace,
        /// Frozen request if an ordinary language fallback was prepared.
        language: Option<Box<LanguageRequest>>,
    },
    /// No callable implementation. Consultation records an abstention.
    Unavailable {
        /// Unsuccessful provider attempts in resolution order.
        trace: Trace,
    },
}

type Points = BTreeMap<DecisionPointKey, Point>;

impl Point {
    pub(super) fn is_approval_assessment(&self, key: &DecisionPointKey) -> bool {
        *key == APPROVAL_ASSESSMENT || self.purpose == Purpose::ApprovalAssessment
    }

    pub(super) fn validate(&self, key: &DecisionPointKey) -> Result<(), ConsultationError> {
        // A generic guard can defer to the proposer. Even an abstention
        // must leave the independent permission and approval path in charge.
        if self.is_approval_assessment(key)
            && (!self.shadow || self.policy.mode != DecisionMode::Assist)
        {
            return Err(ConsultationError::ApprovalPolicy(key.to_string()));
        }
        let valid_target = match &self.role {
            Some(role) => !role.as_str().trim().is_empty() && self.backend.is_empty(),
            None => !self.backend.trim().is_empty(),
        };
        if !valid_target
            || self.max_chars == 0
            || (super::turn::observes(key) && (!self.shadow || self.is_approval_assessment(key)))
            || self.prompt_version.trim().is_empty()
        {
            return Err(ConsultationError::Configuration(key.to_string()));
        }
        Ok(())
    }
}

pub(super) fn settings(config: &Config) -> Result<(Points, ResolverInput), ConsultationError> {
    #[derive(Default, Deserialize)]
    struct Settings {
        #[serde(default)]
        points: Points,
    }
    let host = config.host_settings()?;
    let points = host
        .section::<Settings>(&DECISION)?
        .unwrap_or_default()
        .points;
    // A direct registry still needs no role definitions or language providers.
    let input = if points.values().any(|p| p.role.is_some()) {
        load_roles(&host)?.input
    } else {
        ResolverInput::default()
    };
    for (key, point) in &points {
        point.validate(key)?;
        let Some(role) = point.role.as_ref() else {
            continue;
        };
        // load_roles has already rejected cycles and undefined fallbacks.
        let mut current = Some(role);
        while let Some(id) = current {
            let def = input
                .roles
                .get(id)
                .ok_or_else(|| ConsultationError::Configuration(key.to_string()))?;
            if (id == role || point.is_approval_assessment(key) || super::turn::observes(key))
                && def.kind != ModelKind::Decision
            {
                return Err(ConsultationError::Configuration(key.to_string()));
            }
            current = def.fallback.as_ref();
        }
    }
    Ok((points, input))
}

/// Validate host decision points, role kinds and fallback chains offline.
/// Provider availability is checked separately at consultation time.
///
/// # Errors
/// Returns a configuration error for ambiguous or unsafe bindings.
pub fn validate_config(config: &Config) -> Result<(), ConsultationError> {
    settings(config).map(|_| ())
}

impl Registry {
    /// Resolve host points against explicitly registered decision backends
    /// and callable ordinary language providers. Only an explicit fallback
    /// from a decision role can use a language model. A tool observation
    /// never sends its state to that fallback.
    ///
    /// # Errors
    /// Rejects invalid points and duplicate or ambiguous backend names.
    pub fn from_config_with_roles(
        config: &Config,
        backends: impl IntoIterator<Item = Backend>,
        providers: RoleProviders,
    ) -> Result<Self, ConsultationError> {
        let (points, input) = settings(config)?;
        Self::bind(points, backends, Some((input, providers)))
    }

    pub(super) fn bind(
        config: Points,
        backends: impl IntoIterator<Item = Backend>,
        roles: Option<(ResolverInput, RoleProviders)>,
    ) -> Result<Self, ConsultationError> {
        let mut by_name = BTreeMap::new();
        for backend in backends {
            let name = backend.name().to_owned();
            if name.trim().is_empty() || by_name.insert(name.clone(), backend).is_some() {
                return Err(ConsultationError::Configuration(name));
            }
        }
        let available = if config.values().any(|point| point.role.is_some()) {
            let (input, providers) =
                roles.ok_or_else(|| ConsultationError::Configuration("roles".into()))?;
            Some(Arc::new(Registrations::new(input, providers, &by_name)?))
        } else {
            None
        };
        let mut points = BTreeMap::new();
        for (key, point) in config {
            point.validate(&key)?;
            let binding = match (&point.role, &available) {
                (Some(role), Some(registrations)) => {
                    Binding::Role(role.clone(), Arc::clone(registrations))
                }
                _ => Binding::Direct(
                    by_name
                        .get(&point.backend)
                        .cloned()
                        .ok_or_else(|| ConsultationError::Configuration(key.to_string()))?,
                ),
            };
            points.insert(key, (point, binding));
        }
        Ok(Self { points })
    }
}

#[derive(Debug, Clone)]
pub(super) enum Binding {
    Direct(Backend),
    Role(RoleId, Arc<Registrations>),
}

#[derive(Debug)]
pub(super) enum Call {
    Decision(Backend),
    Language(Box<language::Prepared>),
    Skipped(Status),
}

#[derive(Debug)]
pub(super) struct Registrations {
    input: ResolverInput,
    decisions: BTreeMap<(ProviderId, ModelId), Backend>,
    language: RoleProviders,
}

impl Registrations {
    fn new(
        input: ResolverInput,
        language: RoleProviders,
        backends: &BTreeMap<String, Backend>,
    ) -> Result<Self, ConsultationError> {
        let mut decisions = BTreeMap::new();
        for (name, backend) in backends {
            let (provider, model) = name.split_once('/').unwrap_or((name, name));
            if provider.is_empty()
                || model.is_empty()
                || decisions
                    .insert(
                        (ProviderId::from(provider), ModelId::from(model)),
                        backend.clone(),
                    )
                    .is_some()
            {
                return Err(ConsultationError::Configuration(name.clone()));
            }
        }
        Ok(Self {
            input,
            decisions,
            language,
        })
    }
}

impl ModelCatalog for Registrations {
    fn model_info(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelInfo> {
        if self
            .decisions
            .contains_key(&(provider.clone(), model.clone()))
        {
            return Some(ModelInfo {
                kind: ModelKind::Decision,
                ..ModelInfo::default()
            });
        }
        self.language.model_info(provider, model)
    }

    fn model_id(&self, provider: &ProviderId, model: &ModelId) -> Option<ModelId> {
        let key = (provider.clone(), model.clone());
        if self.decisions.contains_key(&key) {
            return Some(key.1);
        }
        self.language.model_id(provider, model)
    }

    fn data_retention(&self, provider: &ProviderId, model: &ModelId) -> Option<Duration> {
        self.language.data_retention(provider, model)
    }
}

struct Available<'a, T> {
    registrations: &'a Registrations,
    language: T,
}

impl<T: ProviderAvailability> ProviderAvailability for Available<'_, T> {
    fn availability(&self, provider: &ProviderId) -> Availability {
        if self
            .registrations
            .decisions
            .keys()
            .any(|(id, _)| id == provider)
        {
            Availability::Available
        } else {
            self.language.availability(provider)
        }
    }

    fn model_availability(
        &self,
        provider: &ProviderId,
        model: &ModelId,
        kind: ModelKind,
    ) -> Availability {
        match kind {
            ModelKind::Decision
                if self
                    .registrations
                    .decisions
                    .contains_key(&(provider.clone(), model.clone())) =>
            {
                Availability::Available
            }
            ModelKind::Decision => Availability::Unavailable {
                reason: format!("no decision backend registered for {provider}/{model}"),
            },
            // This point never borrows a cached access token without the
            // agent loop's fresh grant check.
            ModelKind::Llm
                if self
                    .registrations
                    .language
                    .oauth_account(provider)
                    .is_some() =>
            {
                Availability::Unavailable {
                    reason: "requires refreshable account dispatch".into(),
                }
            }
            ModelKind::Llm => self.language.availability(provider),
        }
    }
}

impl Binding {
    pub(super) fn prepare(
        &self,
        session: &Session,
        subject: &Subject,
        context: &Context,
        question: &DecisionQuestion,
    ) -> Result<(Option<ModelId>, Option<RoleResolution>, Call), ConsultationError> {
        let (role, registrations) = match self {
            Self::Role(role, registrations) => (role, registrations),
            Self::Direct(backend) => {
                return Ok((Some(backend.model()), None, Call::Decision(backend.clone())));
            }
        };
        let available = Available {
            registrations,
            language: registrations
                .language
                .remaining_at(session.env().clock.now()),
        };
        let resolver = Resolver::new(&registrations.input, &available, registrations.as_ref());
        let choice = match resolver.resolve(role) {
            Ok(choice) => choice,
            Err(err) => {
                return Ok((
                    None,
                    Some(RoleResolution::Unavailable {
                        trace: err.trace().clone(),
                    }),
                    Call::Skipped(Status::Unavailable),
                ));
            }
        };
        let (backend, language, call) = if let Some(bound) = registrations
            .decisions
            .get(&(choice.provider.clone(), choice.model.clone()))
        {
            (bound.name().to_owned(), None, Call::Decision(bound.clone()))
        } else {
            let provider = registrations
                .language
                .get(&choice.provider)
                .ok_or_else(|| ConsultationError::Configuration(role.to_string()))?;
            let (language, call) = if subject.operation().is_some() {
                (None, Call::Skipped(Status::Skipped))
            } else {
                language::prepare(provider, session, &choice, context, question)
            };
            (provider.adapter.info().id.to_string(), language, call)
        };
        let record = RoleResolution::Selected {
            served_by: choice.served_by,
            provider: choice.provider,
            backend,
            trace: choice.trace,
            language,
        };
        Ok((Some(choice.model), Some(record), call))
    }
}
