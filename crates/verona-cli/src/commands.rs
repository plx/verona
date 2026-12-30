//! Keyless client for listing slash commands and inspecting their invocation results (#237, #1071),
//! including opt-in native package previews (#1595, #1642).

use crate::{
    args::{ConfigOverride, OverrideParser, rejected},
    output::{lines, tell, write_json, write_json_pretty},
    settings,
};
use anyhow::Result;
use clap::{Args, Subcommand, builder::TypedValueParser};
use serde_json::{Value, json};
use std::{ffi::OsStr, fmt, io::Write, path::PathBuf};
use verona_commands::{
    claude::Sources,
    command::{
        CommandName,
        typed::{CommandCaller, CommandPlacement},
    },
    registry::{CommandInfo, Invocation, Registry, Source, discover_local},
};
use verona_config::{
    load::Config,
    packages::{Candidates, PackageFile},
    paths::StorageLayout,
};
use verona_core::{
    prepare::{
        commands::{BoundCommand, CommandPreview},
        packages::{FrozenPackages, PackagePlan},
    },
    scheduler::SchedulerConfig,
};
use verona_exec::env::Roots;
use verona_tools::validate::{NativeJsonError, NativeSchema, SchemaCache, decode_native_json};
use verona_types::{AbsolutePath, ByteSize, escape::Escaped, resource::ResourceLabel};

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
    /// Check and render a package command offline, with no loads or grants.
    Preview {
        /// Absolute public command label, such as @workspace//review:command.
        label: ResourceLabel,
        /// Package directory relative to the project configuration root.
        #[arg(long, value_name = "DIR")]
        packages: PackageFile,
        /// Requested placement, prompt or scope.
        #[arg(long)]
        placement: CommandPlacement,
        /// Named inputs as a single JSON object.
        #[arg(long, value_name = "JSON", value_parser = ParametersParser)]
        params: Parameters,
    },
}

#[derive(Clone)]
struct Parameters(Value);

impl fmt::Debug for Parameters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Parameters(..)")
    }
}

#[derive(Clone, Copy, Debug)]
struct ParametersParser;

impl TypedValueParser for ParametersParser {
    type Value = Parameters;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Parameters, clap::Error> {
        // The native parser reports only a structural rule. Keep the value
        // out of clap's default invalid-argument diagnostic as well.
        parse_parameters(value.as_encoded_bytes())
            .map(Parameters)
            .map_err(|error| rejected(cmd, arg, &error.to_string()))
    }
}

pub(crate) const PARAMETER_LIMIT: ByteSize = ByteSize::from_mib(1);

pub(crate) fn parse_parameters(bytes: &[u8]) -> Result<Value, NativeJsonError> {
    decode_native_json(bytes, PARAMETER_LIMIT)
}

/// Both preview clients use the same host policy and explicit package source.
pub(crate) struct CommandProject {
    cwd: AbsolutePath,
    layout: StorageLayout,
    config: Config,
    host: Config,
    reads: SchedulerConfig,
    files: settings::ProjectFiles,
}

impl CommandProject {
    pub(crate) fn open(cwd: AbsolutePath, overrides: &[ConfigOverride]) -> Result<Self> {
        let layout = StorageLayout::from_env()?;
        let (config, host) = settings::load(&cwd, &layout, overrides)?;
        let rules = settings::validate_permissions(
            &config,
            &host,
            cwd.as_path(),
            settings::permission_home(),
        )?;
        let reads = settings::reads(rules, settings::visibility(&config)?);
        let files = settings::ProjectFiles::new(&cwd, &reads)?;
        Ok(Self {
            cwd,
            layout,
            config,
            host,
            reads,
            files,
        })
    }

    pub(crate) fn capture(&self, packages: &PackageFile) -> Result<FrozenPackages> {
        let plan = PackagePlan {
            workspace: Some((packages.clone(), Candidates::Immediate)),
            ..PackagePlan::default()
        };
        Ok(plan
            .prepare(
                &self.reads,
                &self.files.root,
                &Roots::new(self.cwd.as_path())?,
            )?
            .freeze([])?)
    }

    fn registry(&self) -> Result<Registry> {
        let claude = settings::instruction_settings(&self.config, &self.host)?
            .sources
            .claude;
        let (registry, diagnostics) = discover(&self.layout, &self.files, claude);
        for diagnostic in diagnostics {
            // A parser's excerpt has lines of its own. Indent them, so that a line
            // break from the file can't start a line that looks like Verona's own.
            let text = Escaped::block(diagnostic).to_string();
            tell("commands", text.replace('\n', "\n  "));
        }
        Ok(registry)
    }
}

pub(crate) fn run(args: &CommandsArgs, out: &mut impl Write) -> Result<()> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let project = CommandProject::open(cwd, &args.overrides)?;
    match &args.action {
        Action::Preview {
            label,
            packages,
            placement,
            params,
        } => {
            let capture = project.capture(packages)?;
            let command = BoundCommand::bind(&capture, &SchemaCache::new(), label.clone())?;
            let preview = command.preview(CommandCaller::User, *placement, params.0.clone())?;
            write_preview(out, &preview, args.json)?;
        }
        Action::List => write_list(out, project.registry()?.list(), args.json)?,
        Action::Invoke { name, arguments } => {
            let result = crate::runtime::one_shot(project.registry()?.invoke(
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

fn write_preview(out: &mut impl Write, preview: &CommandPreview, json: bool) -> Result<()> {
    if json {
        let command = preview.command();
        let declaration = command.definition();
        write_json(
            out,
            &json!({
                "label": declaration.label(),
                "revision": command.revision(),
                "package_revision": command.package_revision(),
                "template": command.template(),
                "caller": preview.caller(),
                "placement": declaration.placement(),
                "parameters": command.parameters().label(),
                "prompt": preview.prompt(),
                "goal": preview.goal(),
                "role": declaration.role(),
                "manuals": command.manuals(),
                "tool_grants": declaration.tool_grants(),
                "result_contract": command.outcome().map(NativeSchema::label),
            }),
        )?;
    } else {
        if preview.goal() != preview.prompt() {
            writeln!(out, "Goal\n{}\n\nPrompt", lines(preview.goal()))?;
        }
        writeln!(out, "{}", lines(preview.prompt()))?;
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
