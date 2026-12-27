//! Keyless client for listing slash commands and inspecting their invocation results (#237, #1071).

use crate::{
    args::{ConfigOverride, OverrideParser},
    output::{lines, tell, write_json, write_json_pretty},
    settings,
};
use anyhow::Result;
use clap::{Args, Subcommand};
use std::{io::Write, path::PathBuf};
use verona_commands::{
    claude::Sources,
    command::CommandName,
    registry::{CommandInfo, Invocation, Registry, Source, discover_local},
};
use verona_config::paths::StorageLayout;
use verona_types::escape::Escaped;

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
    #[arg(short = 'c', long = "config", global = true, value_name = "KEY=VALUE", value_parser = OverrideParser)]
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
    let rules =
        settings::validate_permissions(&config, &host, cwd.as_path(), settings::permission_home())?;
    let reads = settings::reads(rules, settings::visibility(&config)?);
    let files = settings::ProjectFiles::new(&cwd, &reads)?;
    let (registry, diagnostics) = discover(&layout, &files, claude);
    for diagnostic in diagnostics {
        // A parser's excerpt has lines of its own. Indent them, so that a line
        // break from the file can't start a line that looks like Verona's own.
        let text = Escaped::block(diagnostic).to_string();
        tell("commands", text.replace('\n', "\n  "));
    }
    match &args.action {
        Action::List => write_list(out, registry.list(), args.json)?,
        Action::Invoke { name, arguments } => {
            let result = crate::runtime::one_shot(registry.invoke(
                name.as_str(),
                arguments,
                &arguments.join(" "),
            ))??;
            if args.json {
                write_json(out, &result)?;
            } else {
                match result {
                    Invocation::Help { commands } => write_list(out, commands.iter(), false)?,
                    Invocation::Template(command) => writeln!(out, "{}", lines(&command.goal))?,
                    Invocation::Mcp { messages } => write_json_pretty(out, &messages)?,
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn discover(
    layout: &StorageLayout,
    files: &settings::ProjectFiles,
    claude: bool,
) -> (Registry, Vec<String>) {
    let homes = settings::harness_homes();
    let sources = Sources::default();
    discover_local(
        layout,
        &files.root,
        claude.then_some((homes.claude.as_deref(), &sources)),
        files.gate.as_ref(),
    )
}

fn write_list<'a>(
    out: &mut impl Write,
    commands: impl Iterator<Item = &'a CommandInfo>,
    json: bool,
) -> Result<()> {
    if json {
        write_json(out, &commands.collect::<Vec<_>>())?;
    } else {
        for command in commands {
            let source = match &command.source {
                Source::Builtin => "built-in".to_owned(),
                Source::File { path, .. } => path.display().to_string(),
                Source::Mcp { server, .. } => format!("MCP {server}"),
            };
            let hint = command.argument_hint.as_ref();
            let hint = hint.map_or_default(|hint| format!(" {hint}"));
            let row = format!(
                "/{}{hint} — {} ({source})",
                command.name, command.description
            );
            writeln!(out, "{}", Escaped::line(row))?;
        }
    }
    Ok(())
}
