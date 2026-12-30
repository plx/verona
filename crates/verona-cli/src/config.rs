//! Inspect and validate the same layered configuration as headless runs (#193).

use std::{io::Write, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use verona_config::{
    escape::escape_toml,
    layer::{KeyPath, Origin, Source},
    paths::StorageLayout,
};
use verona_hooks::{Point, Registry};
use verona_roles::config::load_roles;

use crate::{
    Exit,
    args::{ConfigOverride, OverrideParser},
    output::write_json_pretty,
    settings::{
        self,
        catalog::LoadError,
        offline::{SETTINGS, Views},
    },
};
use verona_types::{AbsolutePath, error::ErrorChain, escape::Escaped};

/// Options shared by configuration inspection commands.
#[derive(Debug, Args)]
pub(crate) struct ConfigArgs {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Read configuration for this working directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Override a configuration value. Later overrides win.
    #[arg(short = 'c', long = "config", global = true, value_name = "KEY=VALUE", value_parser = OverrideParser)]
    overrides: Vec<ConfigOverride>,
    #[command(subcommand)]
    view: View,
}

#[derive(Debug, Subcommand)]
enum View {
    /// Follow changes to effective configuration keys.
    Watch,
    /// Print the merged configuration.
    Show,
    /// Show the effective and overridden sources of a dotted key.
    Explain {
        /// Dotted TOML key, including quoted segments when needed.
        key: KeyPath,
    },
    /// Check the configuration and report warnings.
    Validate,
}

pub(crate) fn run(args: &ConfigArgs, out: &mut impl Write) -> Result<Exit> {
    match inspect(args, out) {
        Ok(()) => Ok(Exit::Success),
        Err(err) if args.json => {
            let mut report = json!({"error":format!("{err:#}")});
            if matches!(args.view, View::Validate) {
                report["valid"] = json!(false);
            }
            write_json_pretty(out, &report)?;
            Ok(Exit::Failure)
        }
        Err(err) => Err(err),
    }
}

fn inspect(args: &ConfigArgs, out: &mut impl Write) -> Result<()> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    if matches!(args.view, View::Watch) {
        return watch(args, &cwd, out);
    }
    let layout = StorageLayout::from_env()?;
    let (config, host) = settings::load(&cwd, &layout, &args.overrides)?;
    match &args.view {
        #[expect(
            clippy::unreachable,
            reason = "this function returns for `Watch` before it loads the settings"
        )]
        View::Watch => unreachable!("watch runs against an ongoing loader"),
        View::Show => {
            if args.json {
                write_json_pretty(
                    out,
                    &config_json(&toml::Value::Table(config.values().clone())),
                )
            } else {
                let text = toml::to_string_pretty(config.values())?;
                write!(out, "{}", escape_toml(&text))?;
                Ok(())
            }
        }
        View::Explain { key } => {
            config
                .get(key)
                .with_context(|| format!("configuration key {key} is unset"))?;
            let mut leaves = Vec::new();
            for (leaf, provenance) in config.provenance_under(key) {
                let value = config
                    .get(leaf)
                    .context("missing configuration value for recorded source")?;
                if args.json {
                    leaves.push(json!({"key":leaf.to_string(), "value":config_json(value),
                        "effective":origin(&provenance.effective),
                        "overridden":provenance.overridden.iter().map(origin).collect::<Vec<_>>() }));
                } else {
                    writeln!(out, "{leaf} = {}", escape_toml(&value.to_string()))?;
                    writeln!(out, "  Set by {}", source_label(&provenance.effective))?;
                    for source in &provenance.overridden {
                        writeln!(out, "  Overrides {}", source_label(source))?;
                    }
                }
            }
            if args.json {
                write_json_pretty(out, &json!({"key":key.to_string(), "values":leaves}))?;
            }
            Ok(())
        }
        View::Validate => {
            let views = Views {
                config: &config,
                host: &host,
                layout: &layout,
                cwd: &cwd,
            };
            for setting in SETTINGS {
                (setting.read)(&views)?;
            }
            let roles = load_roles(&config)?;
            let hooks = settings::hooks(&config, &host, &cwd)?;
            let chat = settings::providers::chat::Clients::load(&host)?;
            let catalog = settings::catalog::load(&layout, &chat).map_err(LoadError::with_file)?;
            let (_, servers) = settings::inspect_mcp_servers(&config, &host, &layout, &cwd)?;
            let mut warnings: Vec<_> = config.warnings().iter().map(ToString::to_string).collect();
            warnings.extend(
                roles
                    .warnings
                    .iter()
                    .map(|w| format!("Suspicious role setting at {}.", w.key)),
            );
            warnings.extend(catalog.unused());
            warnings.extend(unreachable_end_hooks(&hooks));
            warnings.extend(servers.unmatched.values().map(ToString::to_string));
            if args.json {
                write_json_pretty(out, &json!({"valid":true, "warnings":warnings}))
            } else {
                for warning in warnings {
                    writeln!(out, "Warning: {}", Escaped::line(warning))?;
                }
                writeln!(out, "Configuration is valid.")?;
                Ok(())
            }
        }
    }
}

/// Name the accepted `session_end` handlers that no CLI session reaches.
/// Only an explicit end of the session delivers that point, and `run`,
/// `serve` and `sessions resume` leave every session resumable (#399).
pub(crate) fn unreachable_end_hooks(hooks: &Registry) -> Option<String> {
    let names: Vec<_> = hooks
        .matching(Point::SessionEnd)
        .map(|(name, _)| format!("`{name}`"))
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "Hook handlers at session_end will not run under the verona CLI, which cannot end \
             a session yet (https://github.com/plx/verona/issues/399): {}.",
            names.join(", ")
        )
    })
}

fn source_label(source: &Source) -> String {
    if matches!(source.origin, Origin::Flag { .. }) {
        "command-line override (flags layer)".into()
    } else {
        source.to_string()
    }
}

fn origin(source: &Source) -> Value {
    let mut value = match &source.origin {
        Origin::Builtin | Origin::Flag { .. } => json!({}),
        Origin::Env { var } => json!({"variable":var}),
        Origin::File { path, location } => {
            let mut detail = json!({"file":path});
            if let Some(location) = location {
                detail["line"] = json!(location.line);
                detail["column"] = json!(location.column);
            }
            detail
        }
    };
    value["layer"] = json!(source.layer.name());
    value
}

// JSON has no native date, NaN or infinity. Preserve their TOML spelling.
fn watch(args: &ConfigArgs, cwd: &AbsolutePath, out: &mut impl Write) -> Result<()> {
    let loader = settings::loader(cwd, &StorageLayout::from_env()?, &args.overrides)?;
    let mut watcher = verona_config::watch::ConfigWatcher::new(loader)?;
    if args.json {
        writeln!(out, "{}", json!({"event":"ready"}))?;
    } else {
        writeln!(out, "Watching configuration")?;
    }
    out.flush()?;
    loop {
        match watcher.wait_for_change() {
            Ok(event) => {
                let keys: Vec<_> = event.keys.iter().map(ToString::to_string).collect();
                if args.json {
                    let effective: Vec<_> = event
                        .effective_keys
                        .iter()
                        .map(ToString::to_string)
                        .collect();
                    writeln!(
                        out,
                        "{}",
                        json!({"event":"changed","keys":keys,"effective_keys":effective})
                    )?;
                } else {
                    writeln!(out, "Changed {}", keys.join(", "))?;
                }
            }
            Err(error) => {
                if args.json {
                    writeln!(
                        out,
                        "{}",
                        json!({"event":"error","error":ErrorChain::new(&error).to_string()})
                    )?;
                } else {
                    writeln!(out, "Configuration error: {}", ErrorChain::new(&error))?;
                }
            }
        }
        out.flush()?;
    }
}

fn config_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::Datetime(date) => json!(date.to_string()),
        toml::Value::Float(number) if !number.is_finite() => json!(value.to_string()),
        toml::Value::Array(values) => values.iter().map(config_json).collect(),
        toml::Value::Table(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.clone(), config_json(value)))
                .collect(),
        ),
        scalar => json!(scalar),
    }
}

#[cfg(test)]
mod tests {
    use super::config_json;
    use proptest::prelude::*;
    use serde_json::{Value, json};

    fn json_settings() -> impl Strategy<Value = Value> {
        prop_oneof![
            any::<bool>().prop_map(|v| json!(v)),
            any::<i64>().prop_map(|v| json!(v)),
            ".{0,20}".prop_map(Value::String),
        ]
        .prop_recursive(4, 40, 5, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
                prop::collection::btree_map(".{0,10}", inner, 0..5)
                    .prop_map(|map| Value::Object(map.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn nested_json_compatible_settings_keep_their_keys_values_and_types(expected in json_settings()) {
            let value = toml::Value::try_from(&expected).expect("TOML-compatible value");
            prop_assert_eq!(config_json(&value), expected);
        }
    }
}
