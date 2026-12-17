//! Keyless client for listing slash commands and inspecting their invocation results (#237).

use crate::{args::ConfigOverride, settings};
use anyhow::Result;
use clap::{Args, Subcommand};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use verona_commands::{
    claude::Sources,
    command::CommandName,
    registry::{CommandInfo, Invocation, Registry, Source, discover_local},
};
use verona_config::paths::StorageLayout;
use verona_instructions::layouts::HarnessHomes;

/// Options shared by slash-command operations.
#[derive(Debug, Args)]
pub(crate) struct CommandsArgs {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Discover commands for this working directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Override a configuration value.
    #[arg(short = 'c', long = "config", global = true, value_name = "KEY=VALUE")]
    overrides: Vec<ConfigOverride>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List commands with their origin and argument hints.
    List,
    /// Invoke a command and print its help, rendered template, or MCP messages.
    Invoke {
        /// Slash command name (with or without the slash).
        #[arg(value_parser = CommandName::from_typed)]
        name: CommandName,
        /// Arguments passed in the given order. Use -- before option-like values.
        arguments: Vec<String>,
    },
}

pub(crate) fn run(args: &CommandsArgs, out: &mut impl Write) -> Result<()> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let layout = StorageLayout::from_env()?;
    let (config, host) = settings::load(&cwd, &layout, &args.overrides)?;
    let claude = settings::instruction_settings(&config, &host)?
        .sources
        .claude;
    let registry = registry(&layout, &cwd, claude);
    match &args.action {
        Action::List => write_list(out, registry.list(), args.json)?,
        Action::Invoke { name, arguments } => {
            let result = crate::runtime::one_shot(registry.invoke(
                name.as_str(),
                arguments,
                &arguments.join(" "),
            ))??;
            if args.json {
                serde_json::to_writer(&mut *out, &result)?;
                writeln!(out)?;
            } else {
                match result {
                    Invocation::Help { commands } => write_list(out, commands.iter(), false)?,
                    Invocation::Template(command) => writeln!(out, "{}", command.goal)?,
                    Invocation::Mcp { messages } => {
                        serde_json::to_writer_pretty(&mut *out, &messages)?;
                        writeln!(out)?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::print_stderr,
    reason = "discovery problems go to stderr, which keeps them out of the output on stdout"
)]
pub(crate) fn registry(layout: &StorageLayout, cwd: &Path, claude: bool) -> Registry {
    let homes = HarnessHomes::from_env();
    let sources = Sources::default();
    let (registry, diagnostics) = discover_local(
        layout,
        &settings::config_root(cwd),
        claude.then_some((homes.claude.as_deref(), &sources)),
    );
    for diagnostic in diagnostics {
        eprintln!("verona commands: {diagnostic}");
    }
    registry
}

fn write_list<'a>(
    out: &mut impl Write,
    commands: impl Iterator<Item = &'a CommandInfo>,
    json: bool,
) -> Result<()> {
    if json {
        serde_json::to_writer(&mut *out, &commands.collect::<Vec<_>>())?;
        writeln!(out)?;
    } else {
        for command in commands {
            let source = match &command.source {
                Source::Builtin => "built-in".to_owned(),
                Source::File { path, .. } => path.display().to_string(),
                Source::Mcp { server, .. } => format!("MCP {server}"),
            };
            write!(out, "/{}", command.name)?;
            if let Some(hint) = &command.argument_hint {
                write!(out, " {hint}")?;
            }
            writeln!(out, " — {} ({source})", command.description)?;
        }
    }
    Ok(())
}
