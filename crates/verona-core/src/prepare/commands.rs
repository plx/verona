//! Bind and preview typed command resources without running a session (#1595).
//!
//! A host selecting an alias first resolves it through the frozen package
//! bindings. An absolute label still needs a public export of the right kind.
//! No registry lookup, role choice or grant is inferred from rendered text.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
};

use serde_json::Value;
use verona_commands::command::typed::{
    CommandCaller, CommandPlacement, ManualRequest, TypedCommand, TypedCommandError,
};
use verona_config::resources::BindingError;
use verona_prompt::template::TemplateRef;
use verona_tools::validate::{NativeSchema, NativeSchemaError, SchemaBoundary, SchemaCache};
use verona_types::{
    Blake3Digest,
    resource::{ManualSelection, ResourceKind, ResourceLabel, ResourceRef},
};

use crate::capabilities::{ManualBindingError, ManualBudget};

use super::{
    packages::FrozenPackages,
    render::{CheckedTemplate, RenderError},
    schemas::{SchemaBindingError, SchemaSource},
};

/// A rejected command needs no object writes, model request or active scope.
#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    /// A private, unknown or incompatible export.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// The capture lacks a declared file or its revision.
    #[error("missing captured command or revision")]
    MissingSource,
    /// Invalid static metadata or a disallowed invocation.
    #[error(transparent)]
    Declaration(#[from] TypedCommandError),
    /// A required manual was unavailable to this command.
    #[error("cannot bind a required manual")]
    Manual(#[from] ManualBindingError),
    /// Invalid parameter or outcome contract.
    #[error(transparent)]
    Schema(#[from] SchemaBindingError),
    /// The supplied named input does not satisfy the declared contract.
    #[error(transparent)]
    Parameters(#[from] NativeSchemaError),
    /// The requested prompt or goal could not be rendered.
    #[error(transparent)]
    Render(#[from] RenderError),
    /// Rendering produced only whitespace.
    #[error("expected a nonblank prompt and goal")]
    Empty,
    /// The complete version identity could not be computed.
    #[error("encoding the command revision failed")]
    Revision(#[from] serde_json::Error),
}

/// One frozen declaration and its checked parameter, rendering and
/// outcome contracts. A host may reuse this for multiple invocations.
#[derive(Clone, Debug)]
pub struct BoundCommand {
    definition: TypedCommand,
    prompt: CheckedTemplate,
    goal: Option<CheckedTemplate>,
    manuals: Vec<ManualSelection>,
    outcome: Option<NativeSchema>,
    revision: Blake3Digest,
}

impl BoundCommand {
    /// Bind all references against the same frozen package inventory.
    ///
    /// # Errors
    ///
    /// Rejects unavailable exports, invalid declarations and unsupported
    /// contracts. No live file is read here or during preview.
    pub fn bind(
        frozen: &FrozenPackages,
        cache: &SchemaCache,
        label: ResourceLabel,
    ) -> Result<Self, PreviewError> {
        let packages = frozen.prepared();
        let label = packages.bindings().resolve(
            None,
            ResourceRef::Absolute(label),
            ResourceKind::Command,
        )?;
        let source = packages
            .inventory()
            .source(&label)
            .ok_or(PreviewError::MissingSource)?;
        let package = frozen
            .revision(&label.package)
            .ok_or(PreviewError::MissingSource)?;
        let definition = TypedCommand::parse(label, source)?;
        let schema = |boundary, reference: &ResourceRef| {
            packages.bind_schema(
                cache,
                definition.label(),
                boundary,
                SchemaSource::Reference(reference.clone()),
                |id| frozen.revision(id),
            )
        };
        let parameters = schema(SchemaBoundary::Parameters, definition.parameters())?;
        let outcome = definition
            .result_contract()
            .map(|reference| schema(SchemaBoundary::Outcome, reference))
            .transpose()?;
        let mut manuals = Vec::new();
        let mut bound = BTreeMap::new();
        let mut budget = ManualBudget::new();
        for request in definition.manuals() {
            let (reference, section) = match request {
                ManualRequest::Whole(manual) => (manual, None),
                ManualRequest::Section { manual, section } => (manual, Some(section.clone())),
            };
            let label = reference
                .clone()
                .expand(Some(&definition.label().package))
                .map_err(BindingError::from)?;
            // Parse each frozen manual once even for several section requests.
            let manual = match bound.entry(label.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let manual = frozen.manual_dependency(definition.label(), &label)?;
                    let fragments = manual.select(None).map_err(ManualBindingError::from)?;
                    budget.charge(fragments)?;
                    entry.insert(manual)
                }
            };
            manual
                .select(section.as_ref())
                .map_err(ManualBindingError::from)?;
            manuals.push(ManualSelection { label, section });
        }
        let (prompt, goal) = definition.templates(package)?;
        let check = |template| CheckedTemplate::bind(cache, template, &parameters);
        let prompt = check(prompt)?;
        let goal = goal.map(check).transpose()?;
        // Prompt identity covers the entire file (including metadata), the
        // transitive package revision, render profile and input contract.
        let revision = Blake3Digest::of(&serde_json::to_vec(&(
            "typed-command-v1",
            prompt.revision(),
            goal.as_ref().map(CheckedTemplate::revision),
            &manuals,
            outcome
                .as_ref()
                .map(|contract| (contract.label(), contract.revision(), contract.canonical())),
        ))?);
        Ok(Self {
            definition,
            prompt,
            goal,
            manuals,
            outcome,
            revision,
        })
    }

    /// Validate before expansion. The caller and requested placement come
    /// from the host, independently of the command file and named arguments.
    ///
    /// # Errors
    ///
    /// Refuses a disallowed invocation, bad parameters or invalid expansion.
    pub fn preview(
        &self,
        caller: CommandCaller,
        placement: CommandPlacement,
        parameters: Value,
    ) -> Result<CommandPreview, PreviewError> {
        self.definition.authorize(caller, placement)?;
        // Check the parameter record first for field-level diagnostics
        // relative to the caller's document, and before cloning any input.
        self.prompt.input().validate(&parameters)?;
        let prompt = self.prompt.render_command(parameters.clone())?;
        let goal = match &self.goal {
            Some(template) => template.render_command(parameters.clone())?,
            None => prompt.clone(),
        };
        if prompt.trim().is_empty() || goal.trim().is_empty() {
            return Err(PreviewError::Empty);
        }
        Ok(CommandPreview {
            command: self.clone(),
            caller,
            parameters,
            prompt,
            goal,
        })
    }

    /// Static metadata and exact definition bytes.
    #[must_use]
    pub const fn definition(&self) -> &TypedCommand {
        &self.definition
    }

    /// Version identity across the definition, contracts and dependencies.
    #[must_use]
    pub const fn revision(&self) -> Blake3Digest {
        self.revision
    }

    /// Identity of the containing package and its transitive dependencies.
    #[must_use]
    pub const fn package_revision(&self) -> Blake3Digest {
        self.prompt.template().revision()
    }

    /// Reference to the whole command file.
    #[must_use]
    pub const fn template(&self) -> &TemplateRef {
        self.prompt.template().template_ref()
    }

    /// Resolved requests in declaration order. Preview loads none of them.
    #[must_use]
    pub fn manuals(&self) -> &[ManualSelection] {
        &self.manuals
    }

    /// Parameter contract as resolved in the frozen inventory.
    #[must_use]
    pub const fn parameters(&self) -> &NativeSchema {
        self.prompt.input()
    }

    /// Bound outcome contract for scoped entry.
    #[must_use]
    pub const fn outcome(&self) -> Option<&NativeSchema> {
        self.outcome.as_ref()
    }
}

/// An immutable checked expansion. Only the host that authenticated the
/// invocation can elect to use it. There is no deserialization path.
#[derive(Clone)]
pub struct CommandPreview {
    command: BoundCommand,
    caller: CommandCaller,
    parameters: Value,
    prompt: String,
    goal: String,
}

impl fmt::Debug for CommandPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandPreview")
            .field("label", self.command.definition.label())
            .field("revision", &self.command.revision)
            .field("caller", &self.caller)
            .finish_non_exhaustive()
    }
}

impl CommandPreview {
    /// Bound definition and policy used to prepare this expansion.
    #[must_use]
    pub const fn command(&self) -> &BoundCommand {
        &self.command
    }

    /// The authenticated initiator supplied by the host.
    #[must_use]
    pub const fn caller(&self) -> CommandCaller {
        self.caller
    }

    /// Validated input preserved as supplied, independently of the text.
    #[must_use]
    pub const fn parameters(&self) -> &Value {
        &self.parameters
    }

    /// Exact prompt for expansion or scoped entry.
    #[must_use]
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    /// Separate goal or the prompt itself.
    #[must_use]
    pub fn goal(&self) -> &str {
        &self.goal
    }
}
