//! Owned by #73: CLI skeleton.
//!
//! The `verona` command surface, declared with clap's derive API. This module
//! only parses arguments. Each command's behavior lives in its own module and
//! issue, so later work fills in commands without reshaping this surface:
//!
//! | Command | Issue |
//! | --- | --- |
//! | `run` | #118 |
//! | `tui` | #1633 |
//! | `sessions` | #294 |
//! | `inspect` | #114 |
//! | `models` | #198 |
//! | `doctor` | #293 |

use std::ffi::OsStr;
use std::fmt;
use std::path::PathBuf;

use clap::builder::TypedValueParser;
use clap::error::ErrorKind;
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use verona_commands::command::CommandName;
use verona_config::layer::Override;
use verona_model::id::SessionId;
use verona_telemetry::export::OtlpEndpoint;
use verona_types::{
    HttpEndpoint, InvalidEndpoint, ModelId, RoleId,
    endpoint::{EndpointPolicy, Otlp},
    error::ErrorChain,
};

/// Top-level arguments for the `verona` binary.
#[derive(Debug, Parser)]
#[command(
    name = "verona",
    version,
    about = "A coding-agent harness.",
    long_about = "A coding-agent harness.\n\n\
                  Run `verona run <PROMPT>` for a one-shot headless run, or \
                  `verona <COMMAND> --help` for a command's options.",
    after_long_help = crate::EXIT_CODES_HELP,
    propagate_version = true,
    subcommand_required = true,
    arg_required_else_help = true
)]
pub(crate) struct Cli {
    /// Logging flags, accepted before or after the command name.
    #[command(flatten)]
    pub(crate) logging: LoggingArgs,

    /// The command to run.
    #[command(subcommand)]
    pub(crate) command: Command,
}

/// The `verona` commands.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Run the agent once on a prompt, without an interactive UI.
    Run(RunArgs),
    /// Inspect recordings offline or start a live session explicitly.
    ///
    /// Press n to start or R to resume the selected recording at its current
    /// head. Live setup reads provider credentials only after confirmation.
    /// Use --log-file for diagnostics while the screen is open.
    Tui(TuiArgs),
    /// Serve the session JSON-RPC protocol over stdio or a local socket.
    Serve(crate::serve::ServeArgs),
    /// List, show, and resume sessions.
    Sessions(crate::sessions::SessionsArgs),
    /// Discover and invoke user-facing slash commands.
    Commands(crate::commands::CommandsArgs),
    /// Freeze, run or replay a hypothetical decision evaluation.
    DecisionEval(crate::decision_eval::Args),
    /// Capture or import local Claude Code tool observations for offline evaluation.
    DecisionImport(crate::decision_import::ImportArgs),
    /// Inspect a session's journal, context, and scope tree.
    Inspect(crate::inspect::InspectArgs),
    /// List models and show how roles resolve to them.
    Models(crate::models::ModelsArgs),
    /// Manage credentials in the host credential store.
    Credentials(crate::credentials::CredentialArgs),
    /// Inspect or change trust for a checkout.
    Trust(crate::trust::TrustArgs),
    /// Inspect and validate layered configuration.
    Config(crate::config::ConfigArgs),
    /// Report recorded token usage and estimated USD cost.
    Usage(crate::usage::UsageArgs),
    /// Check the installation, configuration, and credentials.
    Doctor(DoctorArgs),
}

impl Command {
    /// The command's name as typed on the command line.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Run(_) => "run",
            Self::Tui(_) => "tui",
            Self::Serve(_) => "serve",
            Self::Sessions(_) => "sessions",
            Self::Commands(_) => "commands",
            Self::DecisionEval(_) => "decision-eval",
            Self::DecisionImport(_) => "decision-import",
            Self::Inspect(_) => "inspect",
            Self::Models(_) => "models",
            Self::Credentials(_) => "credentials",
            Self::Config(_) => "config",
            Self::Usage(_) => "usage",
            Self::Trust(_) => "trust",
            Self::Doctor(_) => "doctor",
        }
    }
}

/// Logging flags, global to every command.
///
/// Logs go to standard error so they never mix with a command's output.
#[derive(Debug, Clone, Args)]
#[command(next_help_heading = "Logging")]
pub(crate) struct LoggingArgs {
    /// Log more. Repeat for more detail: -v info, -vv debug, -vvv trace.
    #[arg(
        short,
        long,
        global = true,
        action = ArgAction::Count,
        conflicts_with = "quiet"
    )]
    pub(crate) verbose: u8,

    /// Log errors only.
    #[arg(short, long, global = true)]
    pub(crate) quiet: bool,

    /// Set the log level, overriding -v and -q.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub(crate) log_level: Option<LogLevel>,

    /// Log line format.
    #[arg(long, global = true, value_name = "FORMAT", default_value_t = LogFormat::Text)]
    pub(crate) log_format: LogFormat,

    /// Write logs to this file instead of standard error.
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) log_file: Option<PathBuf>,

    /// Export live session metadata to this full OTLP/HTTP traces endpoint.
    #[arg(long, global = true, value_name = "URL", value_parser = EndpointParser::<Otlp>::new("an HTTP(S) traces endpoint"))]
    pub(crate) otel_traces_endpoint: Option<OtlpEndpoint>,
}

impl LoggingArgs {
    /// The level these flags select.
    ///
    /// `--log-level` wins. Otherwise `-q` selects errors only, and each `-v`
    /// raises the default of warnings by one step, up to trace.
    pub(crate) fn level(&self) -> LogLevel {
        if let Some(level) = self.log_level {
            return level;
        }
        if self.quiet {
            return LogLevel::Error;
        }
        match self.verbose {
            0 => LogLevel::Warn,
            1 => LogLevel::Info,
            2 => LogLevel::Debug,
            _ => LogLevel::Trace,
        }
    }
}

/// Clap's error for a failed value parser repeats the rejected value, and a
/// URL can carry a password. This parser's error names the flag and the rule
/// only, so the value never reaches standard error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EndpointParser<P> {
    expected: &'static str,
    policy: std::marker::PhantomData<P>,
}

impl<P> EndpointParser<P> {
    pub(crate) const fn new(expected: &'static str) -> Self {
        Self {
            expected,
            policy: std::marker::PhantomData,
        }
    }
}

impl<P: EndpointPolicy + Send + Sync + 'static> TypedValueParser for EndpointParser<P> {
    type Value = HttpEndpoint<P>;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Self::Value, clap::Error> {
        value
            .to_str()
            .ok_or(InvalidEndpoint::Encoding)
            .and_then(str::parse)
            .map_err(|rule| {
                let rule = format!("expected {}: {}", self.expected, ErrorChain::new(&rule));
                rejected(cmd, arg, &rule)
            })
    }
}

/// The error for a value that breaks `rule`. It names the flag and the rule,
/// not the value.
pub(crate) fn rejected(cmd: &clap::Command, arg: Option<&clap::Arg>, rule: &str) -> clap::Error {
    let message = match arg {
        Some(arg) => format!("invalid value for '{arg}': {rule}"),
        None => format!("invalid value: {rule}"),
    };
    // `Command::error` adds clap's usage line and help hint. It takes
    // `&mut self`, so it formats a copy of the command.
    cmd.clone().error(ErrorKind::ValueValidation, message)
}

/// Parses `-c` arguments for every command that takes them.
///
/// An argument that is not `KEY=VALUE` can still hold a credential, so its
/// text never reaches standard error (#1228). There is no key to name in its
/// place: a value can hold the first `=` too, as padded Base64 does.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OverrideParser;

impl TypedValueParser for OverrideParser {
    type Value = ConfigOverride;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let rule = match value.to_str() {
            None => "the argument is not valid UTF-8",
            Some(text) => match text.parse() {
                Ok(parsed) => return Ok(parsed),
                // The parser's own error quotes the argument.
                Err(_) if text.contains('=') => {
                    "the text before `=` is not a TOML dotted key; quote a segment that \
                     contains spaces, dots or `=`"
                }
                Err(_) => "the argument has no `=`",
            },
        };
        Err(rejected(cmd, arg, &format!("expected KEY=VALUE: {rule}")))
    }
}

/// A log level, from least to most detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub(crate) enum LogLevel {
    /// Errors only.
    Error,
    /// Errors and warnings.
    Warn,
    /// Progress messages.
    Info,
    /// Detail for debugging Verona.
    Debug,
    /// Everything, including per-event detail.
    Trace,
}

/// How log lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogFormat {
    /// Human-readable lines.
    Text,
    /// One JSON object per line.
    Json,
}

impl fmt::Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Text => "text",
            Self::Json => "json",
        })
    }
}

/// Arguments for `verona run`.
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct RunArgs {
    /// The prompt. Omit it, or pass `-`, to read the prompt from standard input.
    #[arg(value_name = "PROMPT")]
    pub(crate) prompt: Option<String>,

    /// Run a registered Markdown command.
    #[arg(
        long,
        value_name = "NAME",
        value_parser = CommandName::from_typed,
        conflicts_with_all = ["prompt", "attachments"]
    )]
    pub(crate) command: Option<CommandName>,

    /// Pass one command argument. Repeat to preserve argument boundaries.
    #[arg(
        long = "command-arg",
        requires = "command",
        value_name = "VALUE",
        allow_hyphen_values = true
    )]
    pub(crate) command_arguments: Vec<String>,

    /// Approve a tool requested by the command for this scope attempt. Repeatable.
    #[arg(long = "command-grant", requires = "command", value_name = "TOOL")]
    pub(crate) command_grants: Vec<String>,

    /// Run as this role instead of the configured default.
    #[arg(long, value_name = "ROLE")]
    pub(crate) role: Option<RoleId>,

    /// Use this model, overriding the model the role resolves to.
    #[arg(short, long, value_name = "MODEL")]
    pub(crate) model: Option<ModelId>,

    /// How to write the run's output to standard output.
    #[arg(
        short,
        long = "output-format",
        value_name = "FORMAT",
        default_value_t = OutputFormat::Text
    )]
    pub(crate) output_format: OutputFormat,

    /// Require a final JSON value matching the JSON Schema in this file.
    #[arg(long, value_name = "FILE")]
    pub(crate) output_schema: Option<PathBuf>,

    /// Attach a file, directory, URL or file#L2-L7 selection. Repeatable.
    #[arg(long = "attach", value_name = "REFERENCE")]
    pub(crate) attachments: Vec<String>,

    /// Maximum correction requests after a schema mismatch (default 2).
    #[arg(long, requires = "output_schema", value_name = "COUNT")]
    pub(crate) schema_retries: Option<u8>,

    /// Work in this directory instead of the current one.
    #[arg(short = 'C', long = "cwd", value_name = "DIR")]
    pub(crate) cwd: Option<PathBuf>,

    /// How tool calls are approved. Defaults to the configured mode.
    #[arg(long, value_name = "MODE")]
    pub(crate) permission_mode: Option<PermissionMode>,

    /// Override a configuration value. Repeatable; later overrides win.
    #[arg(short = 'c', long = "config", value_name = "KEY=VALUE", value_parser = OverrideParser)]
    pub(crate) config: Vec<ConfigOverride>,
}

impl RunArgs {
    /// Where the prompt comes from: the argument, or standard input when the
    /// argument is absent or `-`.
    pub(crate) fn prompt_source(&self) -> PromptSource<'_> {
        match self.prompt.as_deref() {
            None | Some("-") => PromptSource::Stdin,
            Some(text) => PromptSource::Argument(text),
        }
    }
}

/// Where `verona run` reads its prompt from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptSource<'a> {
    /// The prompt was given on the command line.
    Argument(&'a str),
    /// Read the prompt from standard input.
    Stdin,
}

/// How `verona run` writes its output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    /// The final response as plain text.
    #[default]
    Text,
    /// One JSON object with the final result, written when the run ends.
    Json,
    /// One JSON event per line, written as the run progresses.
    StreamJson,
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::StreamJson => "stream-json",
        })
    }
}

/// How tool calls are approved during a run.
///
/// The `--permission-mode` flag's mirror of [`verona_types::PermissionMode`].
/// It exists for clap's `ValueEnum`, whose help text, taken from these doc
/// comments, describes each mode for a headless run. The two convert with
/// `From`, and the tests check that every shared mode has a flag value with
/// the same spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum PermissionMode {
    /// Follow the configured rules, and fail calls that would ask.
    Default,
    /// Also allow file edits inside the working directory.
    AcceptEdits,
    /// Read-only: allow no edits and no commands with side effects.
    Plan,
    /// Allow every tool call. Use only inside a sandbox.
    Bypass,
}

// jscpd:ignore-start Each mirror needs its own exhaustive From, as the protocol's has (#777).
impl From<PermissionMode> for verona_types::PermissionMode {
    fn from(mode: PermissionMode) -> Self {
        match mode {
            PermissionMode::Default => Self::Default,
            PermissionMode::AcceptEdits => Self::AcceptEdits,
            PermissionMode::Plan => Self::Plan,
            PermissionMode::Bypass => Self::Bypass,
        }
    }
}
// jscpd:ignore-end

/// A `-c key=value` configuration override.
///
/// clap parses each argument once with [`OverrideParser`], which uses the
/// configuration layer's own grammar ([`Override::parse`]), and the loader
/// takes the result as it is ([`verona_config::load::Loader::overrides`]).
/// The key is a TOML dotted key, so a quoted segment such as
/// `roles."my role".model` names a key with a space in it, and
/// `roles."a=b".model` one with `=`. The value is kept as written. The
/// configuration layer decides how to interpret it for the key.
pub(crate) type ConfigOverride = Override;

/// Arguments for `verona tui`.
#[derive(Debug, Args)]
pub(crate) struct TuiArgs {
    /// Inspect this working directory (defaults to the current one).
    #[arg(short = 'C', long = "cwd", value_name = "DIR")]
    pub(crate) cwd: Option<PathBuf>,
    /// Open a recorded session for read-only inspection.
    #[arg(long, value_name = "ID")]
    pub(crate) session: Option<SessionId>,
    /// Request this model when starting a new session.
    #[arg(short, long, value_name = "MODEL")]
    pub(crate) model: Option<ModelId>,
    /// For new sessions, choose default (interactive), plan (read only),
    /// accept-edits (allow workspace edits) or bypass (only inside a sandbox).
    #[arg(long, value_name = "MODE", hide_possible_values = true)]
    pub(crate) permission_mode: Option<PermissionMode>,
    /// Override a live setting. Repeatable. Inspection stays offline.
    #[arg(short = 'c', long, value_name = "KEY=VALUE", value_parser = OverrideParser)]
    pub(crate) config: Vec<ConfigOverride>,
    /// Enable offline command previews from this directory under the project configuration root.
    #[arg(long, value_name = "DIR")]
    pub(crate) packages: Option<verona_config::packages::PackageFile>,
}

/// Arguments for `verona doctor`.
#[derive(Debug, Clone, Args)]
pub(crate) struct DoctorArgs {
    /// Write a machine-readable diagnostic report.
    #[arg(long)]
    pub(crate) json: bool,

    /// Check configuration and storage for this working directory.
    #[arg(short = 'C', long = "cwd", value_name = "DIR")]
    pub(crate) cwd: Option<PathBuf>,

    /// Check with a configuration override. Later overrides win.
    #[arg(short = 'c', long = "config", value_name = "KEY=VALUE", value_parser = OverrideParser)]
    pub(crate) config: Vec<ConfigOverride>,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    use verona_config::layer::KeyPath;
    use verona_config::load::ConfigError;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("verona").chain(args.iter().copied()))
    }

    fn parse_run(args: &[&str]) -> RunArgs {
        let mut full = vec!["run"];
        full.extend_from_slice(args);
        match parse(&full).map(|cli| cli.command) {
            Ok(Command::Run(run)) => run,
            other => panic!("expected a run command, got {other:?}"),
        }
    }

    fn error_kind(args: &[&str]) -> ErrorKind {
        match parse(args) {
            Ok(cli) => panic!("expected an error, parsed {cli:?}"),
            Err(err) => err.kind(),
        }
    }

    fn long_help(path: &[&str]) -> String {
        let mut command = Cli::command();
        command.build();
        let mut target = &mut command;
        for name in path {
            target = target
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("no subcommand {name}"));
        }
        // Clap indents the blank line before `[default: ...]`. Trim line ends
        // so the snapshots pass the repository's trailing-whitespace check.
        let help = target.render_long_help().to_string();
        help.lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_command_parses_and_reports_its_name() {
        assert_eq!(
            parse(&["inspect", "context"]).unwrap().command.name(),
            "inspect"
        );
        assert_eq!(parse(&["models", "list"]).unwrap().command.name(), "models");
        for name in ["run", "tui", "sessions", "doctor"] {
            let cli = parse(&[name]).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(cli.command.name(), name);
        }
    }

    #[test]
    fn no_arguments_shows_help() {
        assert_eq!(
            error_kind(&[]),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn unknown_command_is_rejected() {
        assert_eq!(error_kind(&["frobnicate"]), ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn help_and_version_are_not_errors_for_exit_codes() {
        for args in [&["--help"][..], &["run", "--help"], &["--version"]] {
            let Err(err) = parse(args) else {
                panic!("{args:?} should stop parsing");
            };
            assert!(!err.use_stderr(), "{args:?} should print to stdout");
            assert_eq!(err.exit_code(), 0, "{args:?}");
        }
    }

    #[test]
    fn run_defaults() {
        let run = parse_run(&[]);
        assert_eq!(run.prompt, None);
        assert_eq!(run.prompt_source(), PromptSource::Stdin);
        assert_eq!(run.role, None);
        assert_eq!(run.model, None);
        assert_eq!(run.output_format, OutputFormat::Text);
        assert_eq!(run.cwd, None);
        assert_eq!(run.permission_mode, None);
        assert_eq!(run.config, Vec::new());
    }

    #[test]
    fn run_prompt_sources() {
        assert_eq!(
            parse_run(&["fix the build"]).prompt_source(),
            PromptSource::Argument("fix the build")
        );
        assert_eq!(parse_run(&["-"]).prompt_source(), PromptSource::Stdin);
    }

    #[test]
    fn run_accepts_every_option() {
        let run = parse_run(&[
            "--role",
            "reviewer",
            "-m",
            "claude-opus-5-5",
            "--output-format",
            "stream-json",
            "-C",
            "/tmp/work",
            "--permission-mode",
            "accept-edits",
            "-c",
            "model.default=x",
            "--config",
            "limits.turns=3",
            "summarize the diff",
        ]);
        assert_eq!(run.prompt.as_deref(), Some("summarize the diff"));
        assert_eq!(run.role.as_ref().map(RoleId::as_str), Some("reviewer"));
        assert_eq!(
            run.model.as_ref().map(ModelId::as_str),
            Some("claude-opus-5-5")
        );
        assert_eq!(run.output_format, OutputFormat::StreamJson);
        assert_eq!(run.cwd, Some(PathBuf::from("/tmp/work")));
        assert_eq!(run.permission_mode, Some(PermissionMode::AcceptEdits));
        assert_eq!(
            run.config
                .iter()
                .map(|o| (o.key().clone(), o.value()))
                .collect::<Vec<_>>(),
            [
                (KeyPath::new(["model", "default"]), "x"),
                (KeyPath::new(["limits", "turns"]), "3"),
            ]
        );
    }

    #[test]
    fn run_output_formats() {
        for (text, format) in [
            ("text", OutputFormat::Text),
            ("json", OutputFormat::Json),
            ("stream-json", OutputFormat::StreamJson),
        ] {
            assert_eq!(parse_run(&["-o", text]).output_format, format);
            assert_eq!(format.to_string(), text);
        }
        assert_eq!(
            error_kind(&["run", "--output-format", "yaml"]),
            ErrorKind::InvalidValue
        );
    }

    #[test]
    fn run_permission_modes() {
        for (text, mode) in [
            ("default", PermissionMode::Default),
            ("accept-edits", PermissionMode::AcceptEdits),
            ("plan", PermissionMode::Plan),
            ("bypass", PermissionMode::Bypass),
        ] {
            assert_eq!(
                parse_run(&["--permission-mode", text]).permission_mode,
                Some(mode)
            );
        }
        assert_eq!(
            error_kind(&["run", "--permission-mode", "yolo"]),
            ErrorKind::InvalidValue
        );
    }

    #[test]
    fn every_shared_permission_mode_has_a_flag_value_with_its_name() {
        for shared in verona_types::PermissionMode::ALL {
            let flag = parse_run(&["--permission-mode", shared.as_str()])
                .permission_mode
                .expect("a mode");
            assert_eq!(verona_types::PermissionMode::from(flag), shared);
        }
        assert_eq!(
            PermissionMode::value_variants().len(),
            verona_types::PermissionMode::ALL.len()
        );
    }

    #[test]
    fn config_override_parsing() {
        let parsed: ConfigOverride = "a.b = c=d ".parse().expect("valid override");
        assert_eq!(parsed.key(), &KeyPath::new(["a", "b"]));
        assert_eq!(parsed.value(), " c=d ");
        assert_eq!(parsed.to_string(), "a.b= c=d ");
        let empty_value: ConfigOverride = "key=".parse().expect("empty value is allowed");
        assert_eq!(empty_value.value(), "");

        let quoted = parse_run(&["-c", r#"roles."my role".model=x"#]).config;
        let [quoted] = quoted.as_slice() else {
            panic!("expected one override, got {quoted:?}");
        };
        assert_eq!(quoted.key(), &KeyPath::new(["roles", "my role", "model"]));
        assert_eq!(quoted.value(), "x");
        // The loader records the key as written, not as `KeyPath` displays it.
        let single: ConfigOverride = " roles.'my role'.model =x".parse().expect("valid");
        assert_eq!(single.key(), quoted.key());
        assert_eq!(single.to_string(), "roles.'my role'.model=x");

        // A quoted segment can hold `=`. The value is everything after the
        // `=` that ends the key.
        let overrides = parse_run(&["-c", r#"roles."a=b".model=x"#, "-c", "a.b=c=d"]).config;
        assert_eq!(
            overrides
                .iter()
                .map(|o| (o.key().clone(), o.value(), o.to_string()))
                .collect::<Vec<_>>(),
            [
                (
                    KeyPath::new(["roles", "a=b", "model"]),
                    "x",
                    r#"roles."a=b".model=x"#.to_owned()
                ),
                (KeyPath::new(["a", "b"]), "c=d", "a.b=c=d".to_owned()),
            ]
        );

        for text in ["novalue", " =x", "a b=x", r#""a=b""#] {
            assert!(
                matches!(
                    text.parse::<ConfigOverride>(),
                    Err(ConfigError::InvalidOverride { text: t, .. }) if t == text
                ),
                "{text}"
            );
            let Err(err) = parse(&["run", "-c", text]) else {
                panic!("{text} should be rejected");
            };
            assert_eq!(err.kind(), ErrorKind::ValueValidation, "{text}");
            assert_eq!(err.exit_code(), 2, "{text}");
        }
    }

    #[test]
    fn no_command_prints_a_malformed_config_override() {
        fn collect<'a>(
            command: &'a clap::Command,
            path: &[&'a str],
            found: &mut Vec<Vec<&'a str>>,
        ) {
            if command
                .get_arguments()
                .any(|arg| arg.get_short() == Some('c'))
            {
                found.push(path.to_vec());
            }
            for inner in command.get_subcommands() {
                collect(inner, &[path, &[inner.get_name()]].concat(), found);
            }
        }
        let mut root = Cli::command();
        // Building copies the global options into the subcommands.
        root.build();
        let mut commands = Vec::new();
        collect(&root, &[], &mut commands);
        for expected in [
            &["run"][..],
            &["serve"],
            &["doctor"],
            &["config", "validate"],
        ] {
            assert!(commands.iter().any(|c| c == expected), "{commands:?}");
        }
        for command in commands {
            for (text, reason) in [
                (r#"mystery "sentinel""#, "the argument has no `=`"),
                (
                    "my key=sentinel",
                    "the text before `=` is not a TOML dotted key",
                ),
                // The first `=` can belong to the value.
                (
                    "my_key: sentinel==",
                    "the text before `=` is not a TOML dotted key",
                ),
            ] {
                let Err(err) = parse(&[&command[..], &["-c", text]].concat()) else {
                    panic!("{command:?} should reject {text}");
                };
                assert_eq!(err.kind(), ErrorKind::ValueValidation, "{command:?}");
                let message = err.render().to_string();
                let expected = format!(
                    "invalid value for '--config <KEY=VALUE>': expected KEY=VALUE: {reason}"
                );
                assert!(message.contains(&expected), "{command:?}: {message}");
                assert!(!message.contains("sentinel"), "{command:?}: {message}");
                assert!(!message.contains("my"), "{command:?}: {message}");
            }
        }
    }

    #[test]
    fn logging_defaults_to_warn_and_text() {
        let cli = parse(&["doctor"]).expect("parses");
        assert_eq!(cli.logging.level(), LogLevel::Warn);
        assert_eq!(cli.logging.log_format, LogFormat::Text);
        assert_eq!(cli.logging.log_file, None);
    }

    #[test]
    fn logging_verbosity_steps() {
        for (args, level) in [
            (&["-q", "doctor"][..], LogLevel::Error),
            (&["-v", "doctor"], LogLevel::Info),
            (&["-vv", "doctor"], LogLevel::Debug),
            (&["-vvv", "doctor"], LogLevel::Trace),
            (&["-vvvvv", "doctor"], LogLevel::Trace),
            (&["-v", "--log-level", "error", "doctor"], LogLevel::Error),
            (&["-q", "--log-level", "trace", "doctor"], LogLevel::Trace),
        ] {
            let cli = parse(args).expect("parses");
            assert_eq!(cli.logging.level(), level, "{args:?}");
        }
    }

    #[test]
    fn logging_flags_are_global() {
        let cli = parse(&[
            "run",
            "hi",
            "-vv",
            "--log-format",
            "json",
            "--log-file",
            "verona.log",
        ])
        .expect("parses");
        assert_eq!(cli.logging.level(), LogLevel::Debug);
        assert_eq!(cli.logging.log_format, LogFormat::Json);
        assert_eq!(cli.logging.log_file, Some(PathBuf::from("verona.log")));
        assert_eq!(cli.command.name(), "run");
    }

    #[test]
    fn otel_traces_endpoint_is_checked_while_parsing() {
        let url = "http://127.0.0.1:4318/v1/traces";
        for args in [
            &["--otel-traces-endpoint", url, "doctor"][..],
            &["serve", "--otel-traces-endpoint", url],
        ] {
            let cli = parse(args).unwrap_or_else(|err| panic!("{args:?}: {err}"));
            let endpoint = cli.logging.otel_traces_endpoint.expect("endpoint");
            assert_eq!(endpoint.as_str(), url);
        }
        for value in [
            "not-a-url",
            "https://user:secret@collector.example/v1/traces",
        ] {
            let Err(err) = parse(&["run", "--otel-traces-endpoint", value, "hi"]) else {
                panic!("{value} should not parse");
            };
            assert_eq!(err.kind(), ErrorKind::ValueValidation);
            let message = err.render().to_string();
            assert!(
                message.contains("invalid value for '--otel-traces-endpoint <URL>': expected"),
                "{message}"
            );
            assert!(!message.contains(value), "{message}");
            assert!(!message.contains("secret"), "{message}");
        }
    }

    #[test]
    fn verbose_and_quiet_conflict() {
        assert_eq!(
            error_kind(&["-v", "-q", "doctor"]),
            ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn help_snapshot() {
        insta::assert_snapshot!("help", long_help(&[]));
    }

    #[test]
    fn help_snapshot_for_each_command() {
        for name in [
            "run",
            "tui",
            "serve",
            "sessions",
            "commands",
            "decision-eval",
            "decision-import",
            "inspect",
            "models",
            "credentials",
            "trust",
            "config",
            "usage",
            "doctor",
        ] {
            insta::assert_snapshot!(format!("help_{name}"), long_help(&[name]));
        }
    }
}
