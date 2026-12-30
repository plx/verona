//! Read and check an explicit package source off the UI thread (#1642).
//!
//! Only presentation data crosses back. A checked command carries its own
//! private source and contracts, and cannot serve as authority to submit.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::Value;
use verona_commands::command::typed::{CommandCaller, CommandPlacement};
use verona_config::{packages::PackageFile, resources::ResourceAlias};
use verona_core::prepare::{
    commands::{BoundCommand, CommandPreview, PreviewError},
    packages::FrozenPackages,
};
use verona_tools::validate::SchemaCache;
use verona_types::{
    AbsolutePath, Blake3Digest,
    resource::{ResourceKind, ResourceLabel, ResourceName},
};

use super::super::{Item, Row, safe};
use crate::commands::{CommandProject, parse_parameters};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Selection {
    pub label: ResourceLabel,
    pub revision: Blake3Digest,
    pub placement: CommandPlacement,
}

pub(super) fn placement_label(placement: CommandPlacement) -> &'static str {
    match placement {
        CommandPlacement::Prompt => "Prompt",
        CommandPlacement::Scope => "Scope",
    }
}

#[derive(Clone)]
pub(super) struct Field {
    pub name: String,
    pub hint: String,
    pub suggestion: String,
}

#[derive(Clone)]
pub(super) struct Contract {
    pub selection: Selection,
    pub fields: Vec<Field>,
}

pub(super) struct Catalog {
    pub rows: Vec<Row>,
    pub contracts: BTreeMap<ResourceLabel, Contract>,
}

/// Keep the host's headings separate from untrusted rendered lines.
pub(super) struct Section {
    pub title: &'static str,
    pub lines: Vec<String>,
}

pub(super) enum Outcome {
    List(Catalog),
    Unavailable,
    Invalid { reason: String, pointer: String },
    Checked(Vec<Section>),
}

impl Outcome {
    fn rejected(reason: impl Into<String>) -> Self {
        Self::Invalid {
            reason: reason.into(),
            pointer: String::new(),
        }
    }
}

pub(super) fn read(
    project: &AbsolutePath,
    root: &PackageFile,
    selection: Option<&Selection>,
    text: &str,
) -> Result<Outcome> {
    let capture = CommandProject::open(project.clone(), &[])?.capture(root)?;
    let cache = SchemaCache::new();
    let Some(selection) = selection else {
        return catalog(&capture, &cache).map(Outcome::List);
    };
    let command = BoundCommand::bind(&capture, &cache, selection.label.clone())?;
    if command.revision() != selection.revision {
        return Ok(Outcome::Unavailable);
    }
    let params = match parse_parameters(text.as_bytes()) {
        Ok(params) => params,
        // The native reader reports structural rules only.
        Err(error) => return Ok(Outcome::rejected(error.to_string())),
    };
    Ok(
        match command.preview(CommandCaller::User, selection.placement, params) {
            Ok(checked) => Outcome::Checked(project_preview(&checked)),
            Err(PreviewError::Parameters(error)) if !error.issues.is_empty() => {
                let issue = &error.issues[0];
                Outcome::Invalid {
                    reason: format!(
                        "{} at #{}  {}",
                        issue.code, issue.instance_pointer, issue.hint
                    ),
                    pointer: issue.instance_pointer.clone(),
                }
            }
            // Rendering and binding errors can include private template material.
            Err(PreviewError::Declaration(_)) => Outcome::rejected("Check requested placement"),
            Err(_private) => Outcome::rejected("Cannot render this draft"),
        },
    )
}

fn catalog(capture: &FrozenPackages, cache: &SchemaCache) -> Result<Catalog> {
    let packages = capture.prepared();
    let mut contracts = BTreeMap::new();
    let mut rows = Vec::new();
    for (package, contents) in packages.inventory().packages() {
        for (name, declaration) in contents.resources() {
            if !declaration.public || declaration.kind != ResourceKind::Command {
                continue;
            }
            let label = package.label(name.clone());
            // Unavailable commands have no visible row, diagnostic or count.
            let Ok(bound) = BoundCommand::bind(capture, cache, label.clone()) else {
                continue;
            };
            let definition = bound.definition();
            let placement = definition.placement();
            if definition
                .authorize(CommandCaller::User, placement)
                .is_err()
            {
                continue;
            }
            // Immediate packages have a single segment. Reserve its short
            // name for :command in this panel only, separate from /commands.
            let title = if name.as_str() == "command" {
                let alias = ResourceAlias {
                    kind: ResourceKind::Command,
                    name: ResourceName::new(package.path.as_str())?,
                };
                packages
                    .bindings()
                    .with_aliases([(alias.clone(), label.clone())])?;
                alias.name.to_string()
            } else {
                label.to_string()
            };
            let tools = definition
                .tool_grants()
                .iter()
                .map(ResourceName::as_str)
                .collect::<Vec<_>>();
            let revision = bound.revision();
            rows.push(Row::new(
                Item::Package(label.clone()),
                &title,
                [
                    label.to_string(),
                    definition.description().into(),
                    format!("Placement  {}", placement_label(placement)),
                    format!(
                        "Requested role  {}",
                        definition.role().map_or("none", |role| role.as_str())
                    ),
                    format!(
                        "Requested tools  {}",
                        if tools.is_empty() {
                            "none".into()
                        } else {
                            tools.join(", ")
                        }
                    ),
                    format!("Requested manuals  {}", bound.manuals().len()),
                    format!("Revision  {revision}"),
                    "Preview only. No grants or loads.".into(),
                ],
            ));
            contracts.insert(
                label.clone(),
                Contract {
                    selection: Selection {
                        label,
                        revision,
                        placement,
                    },
                    fields: fields(bound.parameters().inlined()),
                },
            );
        }
    }
    Ok(Catalog { rows, contracts })
}

/// Project hints only. No coercion, field validation or default insertion.
pub(super) fn fields(schema: &Value) -> Vec<Field> {
    let Some(properties) = schema["properties"].as_object() else {
        return Vec::new();
    };
    let required: BTreeMap<_, _> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .enumerate()
        .map(|(index, name)| (name, index))
        .collect();
    let mut fields = Vec::new();
    for (name, property) in properties {
        let kind = if required.contains_key(name.as_str()) {
            "Required"
        } else {
            "Optional"
        };
        let hint = property.get("enum").map_or_else(
            || format!("{kind}  {}", property["type"]),
            |values| format!("{kind}  Choices  {values}"),
        );
        let suggestion = property
            .get("default")
            .map_or_else(String::new, |v| format!("Suggested  {v}"));
        fields.push(Field {
            name: name.clone(),
            hint: safe(&hint),
            suggestion: safe(&suggestion),
        });
    }
    fields.sort_by_key(|field| {
        required
            .get(field.name.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    });
    fields
}

fn project_preview(checked: &CommandPreview) -> Vec<Section> {
    let mut sections = vec![Section {
        title: "Revision",
        lines: vec![checked.command().revision().to_string()],
    }];
    // Keep a bounded, escaped projection. State any omission in the review.
    for (heading, text) in [("Goal", checked.goal()), ("Prompt", checked.prompt())] {
        if heading == "Goal" && checked.goal() == checked.prompt() {
            continue;
        }
        let mut lines = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if index == 128 {
                lines.push("… more lines omitted".into());
                break;
            }
            lines.push(safe(line));
        }
        sections.push(Section {
            title: heading,
            lines,
        });
    }
    sections
}
