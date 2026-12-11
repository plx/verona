//! Offline catalog, role selections and configuration provenance (#198).

use crate::{Exit, args::ConfigOverride, settings};
use anyhow::Result;
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write, path::PathBuf};
use verona_config::{layer::KeyPath, load::Config, paths::StorageLayout};
use verona_core::roles::RoleProviders;
use verona_roles::{
    config::load_roles,
    prefs::{ModelId, PreferenceSource, PrioritySource, ProviderId, Settings},
    resolve::{
        Availability, ProviderAvailability, Resolution, ResolveError, Resolver, ResolverInput,
        Trace, TraceStep,
    },
    role::RoleId,
};

/// Options for catalog and role inspection.
#[derive(Debug, Args)]
pub(crate) struct ModelsArgs {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    /// Read configuration for this working directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Override a configuration value. Later overrides win.
    #[arg(short = 'c', long, global = true, value_name = "KEY=VALUE")]
    config: Vec<ConfigOverride>,

    #[command(subcommand)]
    view: View,
}

#[derive(Debug, Subcommand)]
enum View {
    /// List models in the bundled catalog.
    List,
    /// List configured roles, headless model choices and preference sources.
    Roles,
    /// Resolve one role using the headless runtime's provider availability.
    Resolve {
        /// Name of the role.
        role: String,
        /// Show resolver steps and the layer supplying each preference.
        #[arg(long)]
        explain: bool,
    },
}

pub(crate) fn run(args: &ModelsArgs, out: &mut impl Write) -> Result<Exit> {
    let catalog = verona_catalog::snapshot::bundled()?;
    if matches!(args.view, View::List) {
        if args.json {
            write_json(
                out,
                &json!({"models": catalog.models().collect::<Vec<_>>() }),
            )?;
        } else {
            for model in catalog.models() {
                writeln!(
                    out,
                    "{}/{}  {}  ({} context, {} output tokens)",
                    model.provider, model.id, model.name, model.context_window, model.output_limit
                )?;
            }
        }
        return Ok(Exit::Success);
    }
    let (config, host, roles) = match load(args) {
        Ok(settings) => settings,
        Err(error) if args.json => {
            write_json(out, &json!({"error":error.to_string()}))?;
            return Ok(Exit::Failure);
        }
        Err(error) => return Err(error),
    };
    let registry = RoleProviders::new(catalog);
    let availability = HeadlessAvailability::new(&host);
    let resolver = Resolver::new(&roles, &availability, &registry);
    if let View::Resolve { role, explain } = &args.view {
        let role = RoleId::from(role.as_str());
        let (selection, trace) = evaluate(resolver.resolve(&role));
        let prefs = if *explain {
            trace_sources(&config, &roles, &trace)
        } else {
            Sources::new()
        };
        let exit = if matches!(selection, Choice::Selected { .. }) {
            Exit::Success
        } else {
            Exit::Failure
        };
        if args.json {
            let mut value = serde_json::to_value(&selection)?;
            value["role"] = json!(role);
            if *explain {
                value["trace"] = json!(trace);
                value["sources"] = json!(prefs);
            }
            write_json(out, &value)?;
        } else {
            selection.write(out, &role)?;
            if *explain {
                for step in trace.steps() {
                    writeln!(out, "{step}")?;
                }
                write_sources(out, &prefs)?;
            }
        }
        return Ok(exit);
    }

    let mut choices = BTreeMap::new();
    for (role, definition) in &roles.roles {
        let (choice, _) = evaluate(resolver.resolve(role));
        if !args.json {
            choice.write(out, role)?;
            if !definition.description.is_empty() {
                writeln!(out, "  {}", definition.description)?;
            }
        }
        choices.insert(
            role,
            json!({"definition": definition, "resolution": choice}),
        );
    }
    let mut sources = Sources::new();
    add_sources(&mut sources, &config, &KeyPath::new(["roles"]));
    add_sources(&mut sources, &config, &KeyPath::new(["providers"]));
    if args.json {
        write_json(out, &json!({"roles":choices,"sources":sources}))?;
    } else {
        write_sources(out, &sources)?;
    }
    Ok(Exit::Success)
}

fn load(args: &ModelsArgs) -> Result<(Config, Config, ResolverInput)> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let (config, host) = settings::load(&cwd, &StorageLayout::from_env()?, &args.config)?;
    let roles = load_roles(&config)?.input;
    Ok((config, host, roles))
}

fn write_json(out: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer_pretty(&mut *out, value)?;
    writeln!(out)?;
    Ok(())
}

// Resolve the same host-only credential and transport configuration as run.
// Hold availability fixed across every role in a single diagnostic.
struct HeadlessAvailability(Availability);

impl HeadlessAvailability {
    fn new(host: &Config) -> Self {
        let state = match settings::anthropic_credentials(host) {
            Err(err) => Availability::Unavailable {
                reason: err
                    .downcast_ref::<verona_credentials::resolve::CredentialError>()
                    .map_or_else(
                        || "invalid host credential configuration".to_owned(),
                        ToString::to_string,
                    ),
            },
            Ok(_) if settings::anthropic().is_err() => Availability::Unavailable {
                reason: "invalid Anthropic transport settings".into(),
            },
            Ok(_) => Availability::Available,
        };
        Self(state)
    }
}

impl ProviderAvailability for HeadlessAvailability {
    fn availability(&self, provider: &ProviderId) -> Availability {
        if provider.as_str() == verona_provider_anthropic::lower::PROVIDER {
            self.0.clone()
        } else {
            Availability::Unavailable {
                reason: "no headless transport registered for this provider".into(),
            }
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Choice {
    Selected {
        served_by: RoleId,
        provider: ProviderId,
        model: ModelId,
        settings: Settings,
    },
    Unavailable {
        error: String,
    },
}

impl Choice {
    fn write(&self, out: &mut impl Write, role: &RoleId) -> Result<()> {
        match self {
            Self::Selected {
                served_by,
                provider,
                model,
                ..
            } => {
                write!(out, "{role}: {provider}/{model}")?;
                if role != served_by {
                    write!(out, " (via {served_by})")?;
                }
                writeln!(out)?;
            }
            Self::Unavailable { error } => writeln!(out, "{role}: {error}")?,
        }
        Ok(())
    }
}

fn evaluate(result: Result<Resolution, ResolveError>) -> (Choice, Trace) {
    match result {
        Ok(choice) => (
            Choice::Selected {
                served_by: choice.served_by,
                provider: choice.provider,
                model: choice.model,
                settings: choice.settings,
            },
            choice.trace,
        ),
        Err(err) => (
            Choice::Unavailable {
                error: err.to_string(),
            },
            err.trace().clone(),
        ),
    }
}

#[derive(Serialize)]
struct Source {
    layer: &'static str,
    value: Value,
}
type Sources = BTreeMap<String, Source>;

fn add_sources(sources: &mut Sources, config: &Config, prefix: &KeyPath) {
    for (key, source) in config.provenance_under(prefix) {
        if let Some(value) = config.get(key) {
            sources.insert(
                key.to_string(),
                Source {
                    layer: source.effective.layer.name(),
                    value: json!(value),
                },
            );
        }
    }
}

fn trace_sources(config: &Config, input: &ResolverInput, trace: &Trace) -> Sources {
    let mut sources = Sources::new();
    for step in trace.steps() {
        let TraceStep::Role {
            role,
            providers,
            priority,
            ..
        } = step
        else {
            continue;
        };
        add_sources(
            &mut sources,
            config,
            &KeyPath::new(["roles", role.as_str()]),
        );
        let priority_key = match priority {
            PrioritySource::Global => KeyPath::new(["providers", "priority", "global"]),
            PrioritySource::Role => KeyPath::new(["providers", "priority", "roles", role.as_str()]),
        };
        add_sources(&mut sources, config, &priority_key);
        for provider in providers {
            let Some((_, source)) = input
                .providers
                .get(provider)
                .and_then(|prefs| prefs.for_role(role))
            else {
                continue;
            };
            let key = KeyPath::new(["providers", provider.as_str()]);
            let prefix = match source {
                PreferenceSource::Role => key.child("roles").child(role.as_str()),
                PreferenceSource::ProviderDefault => key.child("default"),
                PreferenceSource::SessionOverride => continue,
            };
            add_sources(&mut sources, config, &prefix);
        }
    }
    sources
}

fn write_sources(out: &mut impl Write, sources: &Sources) -> Result<()> {
    for (key, source) in sources {
        writeln!(out, "  {key} = {} [{}]", source.value, source.layer)?;
    }
    Ok(())
}
