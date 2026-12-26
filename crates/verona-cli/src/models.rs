//! Offline catalog, role selections and configuration provenance (#198).

use crate::settings::{
    catalog::{self, Current, LoadError, Missing},
    providers::{HeadlessProviders, chat::Clients},
};
use crate::{
    Exit,
    args::{ConfigOverride, EndpointParser, OverrideParser},
    output::{shown_after, tell, write_json_pretty},
    settings,
};
use anyhow::Result;
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write, path::PathBuf};
use verona_catalog::{
    model::Catalog,
    refresh::{self, CatalogCache},
};
use verona_config::{
    layer::KeyPath,
    load::Config,
    paths::{PathsError, StorageLayout},
    schema::{PROVIDERS, ROLES},
};
use verona_roles::{
    config::load_roles,
    prefs::{DataPolicy, PreferenceSource, PrioritySource, Settings},
    resolve::{Resolution, ResolveError, Resolver, ResolverInput, Trace, TraceStep},
};
use verona_types::{
    HttpEndpoint, ModelId, ProviderId, RoleId, endpoint::LocalApiRoot, escape::Escaped,
};

/// Options for catalog and role inspection.
#[derive(Debug, Clone, Args)]
pub(crate) struct ModelsArgs {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    /// Read configuration for this working directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Override a configuration value. Later overrides win.
    #[arg(short = 'c', long, global = true, value_name = "KEY=VALUE", value_parser = OverrideParser)]
    config: Vec<ConfigOverride>,

    #[command(subcommand)]
    view: View,
}

#[derive(Debug, Clone, Subcommand)]
enum View {
    /// Read model IDs and serving windows from a loopback server without running a model.
    Discover {
        /// Local dialect (ollama, llama-cpp, lm-studio, vllm).
        #[arg(long)]
        server: verona_provider_compat::chat::local::LocalServer,
        /// Loopback API root, e.g. <http://127.0.0.1:11434/v1>.
        #[arg(long, allow_hyphen_values = true, value_parser = EndpointParser::<LocalApiRoot>::new("a loopback API root ending in /v1"))]
        base_url: HttpEndpoint<LocalApiRoot>,
    },
    /// Fetch and validate the latest model catalog, keeping the previous copy on failure.
    Refresh {
        /// Skip the fetch when the saved catalog is valid, younger than this many
        /// seconds and no older than the bundled one.
        #[arg(long, value_name = "SECONDS")]
        if_older_than: Option<u64>,
        /// Fetch this models.dev-compatible URL.
        #[arg(long, default_value = verona_catalog::snapshot::SNAPSHOT_SOURCE, value_name = "URL")]
        source: String,
    },
    /// List models in the active offline catalog.
    List,
    /// List configured roles, headless model choices and preference sources.
    Roles,
    /// Resolve one role using the headless runtime's provider availability.
    Resolve {
        /// Name of the role.
        role: RoleId,
        /// Show resolver steps and the layer supplying each preference.
        #[arg(long)]
        explain: bool,
    },
}

pub(crate) fn run(args: &ModelsArgs, mut out: impl Write + Send + 'static) -> Result<Exit> {
    if let View::Discover { server, base_url } = &args.view {
        return discover(*server, base_url, args.json, &mut out);
    }
    let layout = StorageLayout::from_env();
    if let View::Refresh {
        source,
        if_older_than,
    } = &args.view
    {
        return refresh(&layout?, source, *if_older_than, args.json, &mut out);
    }
    let layout = match layout {
        Ok(layout) => layout,
        // Without a home directory there are no files of the user to add. Any
        // other error stops the list too, because no session starts with it.
        Err(PathsError::NoHomeDir) if matches!(args.view, View::List) => {
            let bundled = Current::bundled()?;
            return list(&bundled.catalog, &InUse::new(&bundled), args.json, &mut out);
        }
        Err(error) => return failed(error.into(), args.json, &mut out),
    };
    if matches!(args.view, View::List) {
        return match load_catalog(args, &layout) {
            Ok(Loaded { current, .. }) => {
                list(&current.catalog, &InUse::new(&current), args.json, &mut out)
            }
            Err(error) => failed(error, args.json, &mut out),
        };
    }
    let args = args.clone();
    crate::runtime::offline(
        move || {
            let settings = load(&args, &layout);
            Ok((args, settings))
        },
        move |(args, settings)| write_roles(&args, settings, &mut out),
    )
}

/// Reports settings that do not load, as JSON if the answer would be.
fn failed(error: anyhow::Error, json: bool, out: &mut impl Write) -> Result<Exit> {
    if !json {
        return Err(error);
    }
    write_json_pretty(out, &json!({"error":format!("{error:#}")}))?;
    Ok(Exit::Failure)
}

type RoleSettings = (Config, HeadlessProviders, ResolverInput, InUse);

/// Writes the resolution of one role, or every role with its resolution.
fn write_roles(
    args: &ModelsArgs,
    settings: Result<RoleSettings>,
    out: &mut impl Write,
) -> Result<Exit> {
    let (config, providers, roles, in_use) = match settings {
        Ok(settings) => settings,
        Err(error) => return failed(error, args.json, out),
    };
    if !args.json {
        in_use.print();
    }
    let resolver = Resolver::new(&roles, &providers, &providers.registry);
    if let View::Resolve { role, explain } = &args.view {
        let (selection, trace) = evaluate(resolver.resolve(role), &providers.missing);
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
            value["catalog"] = in_use.json;
            if *explain {
                value["trace"] = json!(trace);
                value["sources"] = json!(prefs);
            }
            write_json_pretty(out, &value)?;
        } else {
            selection.write(out, role)?;
            if *explain {
                for step in trace.steps() {
                    writeln!(out, "{}", Escaped::line(step))?;
                }
                write_sources(out, &prefs)?;
            }
        }
        return Ok(exit);
    }

    let mut choices = BTreeMap::new();
    for (role, definition) in &roles.roles {
        let (choice, _) = evaluate(resolver.resolve(role), &providers.missing);
        if !args.json {
            choice.write(out, role)?;
            if !definition.description.is_empty() {
                writeln!(out, "  {}", Escaped::line(&definition.description))?;
            }
        }
        choices.insert(
            role,
            json!({"definition": definition, "resolution": choice}),
        );
    }
    let mut sources = Sources::new();
    add_sources(&mut sources, &config, &ROLES.path());
    add_sources(&mut sources, &config, &PROVIDERS.path());
    if args.json {
        write_json_pretty(
            out,
            &json!({"roles":choices,"sources":sources,"catalog":in_use.json}),
        )?;
    } else {
        write_sources(out, &sources)?;
    }
    Ok(Exit::Success)
}

/// Which catalog an answer is based on, as text and for the JSON answer.
struct InUse {
    text: String,
    json: Value,
}

impl InUse {
    fn new(current: &Current) -> Self {
        Self {
            text: current.in_use(),
            json: current.json(),
        }
    }

    /// Says it beside a text answer. Call it once the settings have loaded: if
    /// they do not load, the error stands alone on standard error. Standard
    /// output holds only the answer, which scripts read.
    fn print(&self) {
        tell(
            "models",
            format_args!("using {}", Escaped::line(&self.text)),
        );
    }
}

fn list(
    catalog: &Catalog,
    in_use: &InUse,
    json_output: bool,
    out: &mut impl Write,
) -> Result<Exit> {
    let models = catalog.models();
    if json_output {
        write_json_pretty(
            out,
            &json!({"models": models.collect::<Vec<_>>(), "catalog": in_use.json}),
        )?;
    } else {
        in_use.print();
        for model in models {
            let row = format!(
                "{}/{}  {}  ({} context, {} output tokens)",
                model.provider, model.id, model.name, model.context_window, model.output_limit
            );
            writeln!(out, "{}", Escaped::line(row))?;
        }
    }
    Ok(Exit::Success)
}

fn discover(
    server: verona_provider_compat::chat::local::LocalServer,
    base_url: &HttpEndpoint<LocalApiRoot>,
    json_output: bool,
    out: &mut impl Write,
) -> Result<Exit> {
    let models = crate::runtime::one_shot(server.discover(base_url.clone()))??;
    if json_output {
        write_json_pretty(out, &json!({"profile":server,"models":models}))?;
    } else {
        for model in models {
            #[expect(
                clippy::use_debug,
                reason = "the ID is a server's text, and `Debug` quotes and escapes it"
            )]
            match (model.context_window, model.suggested_output_limit) {
                (Some(window), Some(limit)) => writeln!(
                    out,
                    "{:?}  {window} context, {limit} suggested output tokens",
                    model.id
                )?,
                _ => writeln!(out, "{:?}  serving window unknown", model.id)?,
            }
        }
    }
    Ok(Exit::Success)
}

fn refresh(
    layout: &StorageLayout,
    source: &str,
    if_older_than: Option<u64>,
    json_output: bool,
    out: &mut impl Write,
) -> Result<Exit> {
    let cache = CatalogCache::new(layout.cache_dir());
    // A mirror may redirect to where it keeps the file. The request carries no
    // key, and the feed is validated before it replaces the saved catalog.
    let http = verona_provider::http::HttpClient::with_redirect_policy(
        verona_provider::http::HttpConfig::default(),
        reqwest::redirect::Policy::default(),
    )?;
    let loaded = crate::runtime::one_shot(cache.refresh(
        &http,
        source,
        if_older_than.map(std::time::Duration::from_secs),
    ))??;
    let shown = write_refreshed(&loaded, json_output, out);
    if loaded.source == refresh::Source::Fetched {
        shown_after("saved the model catalog", "the answer", shown)?;
    } else {
        // The saved catalog was fresh, so nothing has changed.
        shown?;
    }
    Ok(Exit::Success)
}

fn write_refreshed(
    loaded: &refresh::Loaded,
    json_output: bool,
    out: &mut impl Write,
) -> Result<()> {
    let version = loaded.version()?;
    if json_output {
        write_json_pretty(
            out,
            &json!({"source":loaded.source, "version":version, "models":loaded.catalog.len()}),
        )?;
    } else {
        writeln!(out, "{} models, catalog {version}", loaded.catalog.len())?;
    }
    Ok(())
}

/// What every view of the catalog in use needs.
struct Loaded {
    config: Config,
    host: Config,
    chat: Clients,
    current: Current,
}

fn load_catalog(args: &ModelsArgs, layout: &StorageLayout) -> Result<Loaded> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let (config, host) = settings::load(&cwd, layout, &args.config)?;
    let chat = Clients::load(&host)?;
    let current = catalog::load(layout, &chat).map_err(LoadError::with_file)?;
    Ok(Loaded {
        config,
        host,
        chat,
        current,
    })
}

fn load(args: &ModelsArgs, layout: &StorageLayout) -> Result<RoleSettings> {
    let Loaded {
        config,
        host,
        chat,
        current,
    } = load_catalog(args, layout)?;
    let roles = load_roles(&config)?.input;
    let in_use = InUse::new(&current);
    let providers = HeadlessProviders::load(&host, current, &chat)?;
    Ok((config, providers, roles, in_use))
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
        let row = match self {
            Self::Selected {
                served_by,
                provider,
                model,
                ..
            } => {
                let via = if served_by == role {
                    String::new()
                } else {
                    format!(" (via {served_by})")
                };
                format!("{role}: {provider}/{model}{via}")
            }
            Self::Unavailable { error } => format!("{role}: {error}"),
        };
        writeln!(out, "{}", Escaped::line(row))?;
        Ok(())
    }
}

fn evaluate(result: Result<Resolution, ResolveError>, missing: &Missing) -> (Choice, Trace) {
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
        Err(err) => {
            let mut error = err.to_string();
            let skipped = err.trace().skipped();
            let reasons = skipped.map(|(_, provider, reason)| (provider, reason));
            if let Some(advice) = missing.advice(reasons) {
                error.push_str("; ");
                error.push_str(advice);
            }
            (Choice::Unavailable { error }, err.trace().clone())
        }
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
        add_sources(&mut sources, config, &ROLES.key([role.as_str()]));
        let priority_key = match priority {
            PrioritySource::Global => PROVIDERS.key(["priority", "global"]),
            PrioritySource::Role => PROVIDERS.key(["priority", "roles", role.as_str()]),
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
            for name in [DataPolicy::RETENTION, DataPolicy::ZERO_RETENTION_MODELS] {
                add_sources(&mut sources, config, &DataPolicy::key(provider, name));
            }
            let key = PROVIDERS.key([provider.as_str()]);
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
        let row = format!("{key} = {} [{}]", source.value, source.layer);
        writeln!(out, "  {}", Escaped::line(row))?;
    }
    Ok(())
}
