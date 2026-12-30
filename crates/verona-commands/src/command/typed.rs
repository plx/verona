//! Static declarations for native, named-parameter commands (#1595).
//!
//! No positional adapter, argument hint or imported command opts into this
//! policy. The host authenticates the caller and binds the resource references.

use std::{fmt, str::FromStr, sync::Arc};

use serde::{Deserialize, Serialize};
use verona_config::packages::{PackageError, decode_manifest};
use verona_prompt::{
    registry::{ProfileError, ProfileTemplate, TemplateSource},
    template::{RenderProfile, TemplateId, TemplateRef},
};
use verona_types::{
    Blake3Digest, RoleId,
    resource::{ResourceLabel, ResourceName, ResourceRef},
};

use super::{CommandError, definition_ref, frontmatter};

/// Bound per-command resolution work, including repeated section selectors.
const MAX_MANUALS: usize = 512;

/// The initiating actor, authenticated by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandCaller {
    /// A direct, explicit user invocation.
    User,
    /// A request originating from a model. Unsupported in v1.
    Model,
}

/// Where the caller asks to perform the work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandPlacement {
    /// Expand plain text in the current context.
    Prompt,
    /// Enter a new scope with a structured outcome.
    Scope,
}

impl FromStr for CommandPlacement {
    type Err = TypedCommandError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "prompt" => Ok(Self::Prompt),
            "scope" => Ok(Self::Scope),
            _ => Err(TypedCommandError::Placement),
        }
    }
}

/// A required manual or one explicitly indexed fragment. Resolution uses
/// the declaring command's package, never the working directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ManualRequest {
    /// The body and all declared sections.
    Whole(ResourceRef),
    /// A section key is distinct from a package address.
    Section {
        /// Reference to a declared manual.
        manual: ResourceRef,
        /// Literal section name.
        section: ResourceName,
    },
}

/// A static declaration or invocation was rejected before any session work.
#[derive(Debug, thiserror::Error)]
pub enum TypedCommandError {
    /// A package file was not valid UTF-8.
    #[error("command file is not UTF-8")]
    Encoding(#[from] std::str::Utf8Error),
    /// The required delimiters or template identity are invalid.
    #[error(transparent)]
    Definition(#[from] CommandError),
    /// A static header must follow the bounded native YAML grammar.
    #[error("invalid command front matter")]
    Header(#[from] PackageError),
    /// The declared description, body or separate goal is missing text.
    #[error("expected a single-line description and nonblank command text")]
    Empty,
    /// The caller is unsupported or outside the command policy.
    #[error("only direct user invocations are permitted for native commands")]
    Caller,
    /// The requested placement is unsupported or does not match.
    #[error("expected the declared command placement, prompt or scope")]
    Placement,
    /// A prompt cannot carry requirements it has no scope to retain.
    #[error("plain prompts cannot request a goal, role, manuals, outcome or tool grants")]
    PromptRequirements,
    /// A scope must have a declared finish contract.
    #[error("a scoped command requires a result contract")]
    MissingOutcome,
    /// The command requests too many manual or section bindings.
    #[error("a command may request at most {MAX_MANUALS} manual selections")]
    ManualLimit,
    /// The command's text could not be registered under its profile.
    #[error(transparent)]
    Template(#[from] ProfileError),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    description: String,
    parameters: ResourceRef,
    caller: CommandCaller,
    placement: CommandPlacement,
    goal: Option<String>,
    role: Option<RoleId>,
    #[serde(default)]
    manuals: Vec<ManualRequest>,
    #[serde(default)]
    tool_grants: Vec<ResourceName>,
    result_contract: Option<ResourceRef>,
}

/// A full `COMMAND.md` definition. Only the body and an explicit goal
/// field are templates. The host keeps the original bytes for replay.
#[derive(Clone)]
pub struct TypedCommand {
    label: ResourceLabel,
    source: Arc<str>,
    header: Header,
    reference: TemplateRef,
}

impl fmt::Debug for TypedCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedCommand")
            .field("label", &self.label)
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

impl TypedCommand {
    /// Parse a command resolved by the package inventory.
    ///
    /// # Errors
    ///
    /// Rejects invalid static metadata and any unsupported policy.
    pub fn parse(label: ResourceLabel, bytes: &[u8]) -> Result<Self, TypedCommandError> {
        let source = std::str::from_utf8(bytes)?;
        let (yaml, body) = frontmatter(source)?;
        let header: Header = decode_manifest(yaml.as_bytes())?;
        if header.description.trim().is_empty()
            || header.description.chars().any(char::is_control)
            || body.trim().is_empty()
            || header
                .goal
                .as_deref()
                .is_some_and(|goal| goal.trim().is_empty())
        {
            return Err(TypedCommandError::Empty);
        }
        if header.manuals.len() > MAX_MANUALS {
            return Err(TypedCommandError::ManualLimit);
        }
        if header.caller != CommandCaller::User {
            return Err(TypedCommandError::Caller);
        }
        match header.placement {
            CommandPlacement::Prompt
                if header.goal.is_some()
                    || header.role.is_some()
                    || header.result_contract.is_some()
                    || !header.manuals.is_empty()
                    || !header.tool_grants.is_empty() =>
            {
                return Err(TypedCommandError::PromptRequirements);
            }
            CommandPlacement::Scope if header.result_contract.is_none() => {
                return Err(TypedCommandError::MissingOutcome);
            }
            _ => {}
        }
        let reference = definition_ref(
            format!(
                "commands/{}/{}/{}.md",
                label.package.root, label.package.path, label.name
            ),
            source,
        )?;
        Ok(Self {
            label,
            source: source.into(),
            header,
            reference,
        })
    }

    /// Check the authenticated actor and the request independently.
    ///
    /// # Errors
    ///
    /// A denied request cannot fall back to a different placement.
    pub fn authorize(
        &self,
        caller: CommandCaller,
        placement: CommandPlacement,
    ) -> Result<(), TypedCommandError> {
        if self.header.caller != caller {
            return Err(TypedCommandError::Caller);
        }
        if self.header.placement != placement {
            return Err(TypedCommandError::Placement);
        }
        Ok(())
    }

    /// Register only the prompt and optional goal under the frozen revision.
    ///
    /// # Errors
    ///
    /// Fails on an invalid or out-of-profile template.
    pub fn templates(
        &self,
        revision: Blake3Digest,
    ) -> Result<(ProfileTemplate, Option<ProfileTemplate>), TypedCommandError> {
        let prompt = ProfileTemplate::register(
            RenderProfile::Command,
            self.label.clone(),
            revision,
            TemplateSource {
                id: &self.reference.id,
                text: &self.source,
            },
            &[],
        )?;
        let goal = if let Some(text) = &self.header.goal {
            let id = TemplateId::new(format!("{}.goal", self.reference.id))
                .map_err(CommandError::from)?;
            Some(ProfileTemplate::command_field(
                self.label.clone(),
                revision,
                TemplateSource { id: &id, text },
            )?)
        } else {
            None
        };
        Ok((prompt, goal))
    }

    /// Resolved command identity.
    #[must_use]
    pub const fn label(&self) -> &ResourceLabel {
        &self.label
    }

    /// Exact UTF-8 definition, including the static header.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Static description.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.header.description
    }

    /// Declared execution placement.
    #[must_use]
    pub const fn placement(&self) -> CommandPlacement {
        self.header.placement
    }

    /// The required named-parameter contract.
    #[must_use]
    pub const fn parameters(&self) -> &ResourceRef {
        &self.header.parameters
    }

    /// The outcome contract of a scope.
    #[must_use]
    pub const fn result_contract(&self) -> Option<&ResourceRef> {
        self.header.result_contract.as_ref()
    }

    /// Required manual references in declared order.
    #[must_use]
    pub fn manuals(&self) -> &[ManualRequest] {
        &self.header.manuals
    }

    /// Requested tool grants, pending separate host authorization.
    #[must_use]
    pub fn tool_grants(&self) -> &[ResourceName] {
        &self.header.tool_grants
    }

    /// Role requested for this command scope.
    #[must_use]
    pub const fn role(&self) -> Option<&RoleId> {
        self.header.role.as_ref()
    }
}
