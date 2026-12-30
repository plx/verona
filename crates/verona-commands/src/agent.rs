//! Named child-agent profiles with a prompt, tool allow-list and model role (#209),
//! the validated agent name (#775) and the tools that a profile denies (#1328).

use crate::command::{self, definition_name, frontmatter, is_name};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};
use thiserror::Error;
use verona_prompt::template::TemplateRef;
use verona_roles::{
    prefs::SessionOverride,
    resolve::{
        ModelCatalog, ProviderAvailability, Resolution, ResolveError, Resolver, ResolverInput,
    },
};
use verona_types::{ModelId, ProviderId, RoleId};

/// A provider-specific model selected by a named agent definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPin {
    /// The registration key of the provider that serves the model.
    pub provider: ProviderId,
    /// The model id on that provider.
    pub model: ModelId,
}

/// The model that an agent definition selects for its role (#1371).
///
/// A native file can only pin a model.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "ModelPin")]
pub enum AgentModel {
    /// This model, whatever the session that starts the agent runs on.
    Pin(ModelPin),
    /// The model of the session that starts the agent, which is known only
    /// then.
    Parent,
}

impl From<ModelPin> for AgentModel {
    fn from(pin: ModelPin) -> Self {
        Self::Pin(pin)
    }
}

/// Text that is not an [`AgentName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "use an agent name that is not empty and has no '/', '\\', whitespace or control characters"
)]
pub struct AgentNameError;

verona_types::validated_string! {
    /// The name that selects an agent profile: not empty, and no `/`, `\`,
    /// whitespace or control characters. A native profile is named by its
    /// file's stem, and a Claude-compatible profile by its declared name, which
    /// also has to be lowercase letters, digits and hyphens.
    ///
    /// ```
    /// use verona_commands::agent::AgentName;
    ///
    /// let name: AgentName = "auditor".parse()?;
    /// assert_eq!(name.as_str(), "auditor");
    /// assert!("".parse::<AgentName>().is_err());
    /// assert!("code reviewer".parse::<AgentName>().is_err());
    /// # Ok::<(), verona_commands::agent::AgentNameError>(())
    /// ```
    pub struct AgentName(String);
    error = AgentNameError;
    validate = |name: &str| if is_name(name) { Ok(()) } else { Err(AgentNameError) };
}

fn child_role() -> RoleId {
    "child".into()
}
const fn inherit() -> bool {
    true
}

/// Agent profile metadata from YAML frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    /// Human-readable purpose shown in a list of agents.
    pub description: String,
    /// Requested role. Defaults to `child`.
    #[serde(default = "child_role")]
    pub role: RoleId,
    /// Optional model for the requested role. Without one, the role's
    /// preferences choose.
    pub model: Option<AgentModel>,
    /// Allow inheritance of the parent's per-role pins. Defaults to true.
    #[serde(default = "inherit")]
    pub inherit_overrides: bool,
    /// Exact tool names allowed by the profile. Absent permits the host's set.
    pub tools: Option<BTreeSet<String>>,
}

/// Named profile ready to use when delegating to a child session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    /// Name used to select the agent: a native file's stem, or a Claude
    /// profile's declared name.
    pub name: AgentName,
    /// Parsed metadata and role policy.
    pub metadata: Metadata,
    /// The tools that a deny-list names. `metadata.tools` already leaves them
    /// out. A host that adds a tool to that list, as the engine does with
    /// `tool_search`, must not add one of these (#1328). A native profile has
    /// no deny-list.
    pub denied_tools: BTreeSet<String>,
    /// Original Markdown body following the closing delimiter.
    pub prompt: String,
    /// Identity of the complete source file used to create this profile.
    pub reference: TemplateRef,
}

/// Invalid native agent definition.
#[derive(Debug, Error)]
pub enum AgentError {
    /// Bad filename or missing shared frontmatter delimiters.
    #[error(transparent)]
    Format(#[from] command::CommandError),
    /// Malformed or unknown YAML metadata.
    #[error("invalid agent frontmatter")]
    Yaml(#[source] Box<serde_saphyr::Error>),
    /// A required field was blank.
    #[error("agent {0} must contain non-whitespace text")]
    Empty(&'static str),
}

impl Agent {
    /// Parses one native Markdown agent file.
    ///
    /// # Errors
    ///
    /// Reports invalid YAML, fields, delimiters, names or an empty body.
    pub fn parse(path: &Path, source: &str) -> Result<Self, AgentError> {
        let name: AgentName = definition_name(path)?;
        let (header, prompt) = frontmatter(source)?;
        let metadata: Metadata =
            serde_saphyr::from_str(header).map_err(|e| AgentError::Yaml(Box::new(e)))?;
        for (field, value) in [
            ("description", metadata.description.as_str()),
            ("role", metadata.role.as_str()),
            ("prompt", prompt),
        ] {
            if value.trim().is_empty() {
                return Err(AgentError::Empty(field));
            }
        }
        if let Some(AgentModel::Pin(pin)) = &metadata.model
            && (pin.provider.as_str().trim().is_empty() || pin.model.as_str().trim().is_empty())
        {
            return Err(AgentError::Empty("model pin"));
        }
        if metadata
            .tools
            .iter()
            .flatten()
            .any(|tool| tool.trim().is_empty())
        {
            return Err(AgentError::Empty("tool name"));
        }
        Ok(Self {
            reference: command::definition_ref(format!("agents/{name}.md"), source)?,
            name,
            metadata,
            denied_tools: BTreeSet::new(),
            prompt: prompt.to_owned(),
        })
    }

    /// Whether the profile allows a tool that the host already offers.
    #[must_use]
    pub fn allows_tool(&self, tool: &str) -> bool {
        self.metadata
            .tools
            .as_ref()
            .is_none_or(|tools| tools.contains(tool))
    }

    /// Resolves the selected role using Verona's normal role resolver with
    /// the agent's inheritance choice and optional model. No provider call is made.
    ///
    /// `parent` and `parent_model` are the settings and the model of the
    /// session that starts the agent.
    ///
    /// # Errors
    ///
    /// Reports an unavailable role, provider, or unsuitable model with the resolver's trace.
    pub fn resolve(
        &self,
        parent: &ResolverInput,
        parent_model: &ModelPin,
        available: &dyn ProviderAvailability,
        catalog: &dyn ModelCatalog,
    ) -> Result<Resolution, ResolveError> {
        let mut input = parent.clone();
        if !self.metadata.inherit_overrides {
            input.overrides.clear();
        }
        let pin = self.metadata.model.as_ref().map(|model| match model {
            AgentModel::Pin(pin) => pin,
            AgentModel::Parent => parent_model,
        });
        if let Some(pin) = pin {
            input.overrides.insert(
                self.metadata.role.clone(),
                SessionOverride::new(pin.provider.clone(), pin.model.clone()),
            );
        }
        Resolver::new(&input, available, catalog).resolve(&self.metadata.role)
    }
}
