//! Headless prompt execution and streaming output (#118, #1071, #1455).

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use serde_json::json;
use std::io::{Read, Write};
use verona_commands::command::CommandName;
use verona_config::paths::ProjectDataPaths;
use verona_core::{
    api::{Engine, SessionHandle, SessionReader},
    r#loop::{LoopStop, RunOutcome},
};
use verona_model::id::{
    CommandId as ModelCommandId, EventId, IdGen, InvocationId, Seq, SessionId, SystemIdGen,
};
use verona_protocol::{
    command::{ClientCommand, Command, Control, InputPart},
    event::{ClientEvent, Durable, Ephemeral, ErrorInfo, ErrorKind, Notice, OutputPart, Rejection},
};
use verona_types::escape::Escaped;

use crate::{
    Exit,
    args::{LoggingArgs, OutputFormat, PromptSource, RunArgs},
    output::{Output, shown_after, tell, write_json},
    runtime::Interrupt,
};
mod client_error;
pub(crate) mod foreground;
pub(crate) mod profiles;
mod setup;
#[cfg(unix)]
pub(crate) use setup::server_logging;
pub(crate) use setup::{ServerEngine, ServerError, TerminalEngine, TerminalSetup};

/// Automatic discovery diagnostics share only these causes (#1071, #1234, #1372).
/// A parser error can contain the entire rejected document.
#[derive(verona_log::Loggable)]
enum DiscoveryFailure {
    Read(std::io::ErrorKind),
    OutsideBoundary,
    NotFile,
    /// A directory that the search does not enter.
    NotSearched,
    Invalid,
    Unsupported,
    /// The unrecognized field as the file spells it. It can be any text, so
    /// it stays private.
    Misspelled(String),
}

enum RunInput {
    Message(Vec<InputPart>),
    Command {
        name: CommandName,
        arguments: Vec<String>,
        grants: Vec<String>,
    },
}

impl RunInput {
    fn into_command(self, session: SessionId) -> Command {
        match self {
            Self::Message(content) => Command::SendMessage { session, content },
            Self::Command {
                name,
                arguments,
                grants,
            } => Command::InvokeCommand {
                session,
                name: name.into(),
                arguments,
                input: None,
                grants,
            },
        }
    }
}

fn input(args: &RunArgs) -> Result<RunInput> {
    if let Some(name) = &args.command {
        return Ok(RunInput::Command {
            name: name.clone(),
            arguments: args.command_arguments.clone(),
            grants: args.command_grants.clone(),
        });
    }
    let prompt = match args.prompt_source() {
        PromptSource::Argument(prompt) => prompt.to_owned(),
        PromptSource::Stdin => {
            let mut prompt = String::new();
            std::io::stdin()
                .read_to_string(&mut prompt)
                .context("reading prompt from stdin")?;
            prompt
        }
    };
    if prompt.trim().is_empty() {
        bail!("expected a prompt on the command line or standard input");
    }
    let mut content = vec![InputPart::text(prompt)];
    content.extend(
        args.attachments
            .iter()
            .map(|reference| InputPart::Attachment {
                reference: reference.clone(),
            }),
    );
    Ok(RunInput::Message(content))
}

pub(crate) fn run(args: &RunArgs, logging: &LoggingArgs) -> Result<Exit> {
    execute(args, logging, None)
}

pub(crate) fn resume(
    session: SessionId,
    cwd: std::path::PathBuf,
    prompt: Option<String>,
    json: bool,
    logging: &LoggingArgs,
) -> Result<Exit> {
    let args = RunArgs {
        prompt,
        output_format: if json {
            OutputFormat::Json
        } else {
            OutputFormat::Text
        },
        cwd: Some(cwd),
        ..RunArgs::default()
    };
    execute(&args, logging, Some(session))
}

pub(super) enum Opening {
    New {
        controls: Vec<Control>,
        /// Names the project's data directory in an error.
        project: ProjectDataPaths,
    },
    Resume(SessionId),
}

fn execute(args: &RunArgs, logging: &LoggingArgs, existing: Option<SessionId>) -> Result<Exit> {
    // Both can wait for the terminal, so they come before the runtime takes
    // over Ctrl-C. Until then its default action ends the command.
    let input = input(args)?;
    let checkout = setup::Checkout::headless(args, logging, existing)?;
    crate::runtime::run(async |interrupt| {
        let Some(configured) = interrupt.resolving(move || checkout.configure()).await? else {
            return Ok(Exit::Interrupted);
        };
        let engine = Box::pin(configured.engine());
        let Some((engine, opening, structured)) = interrupt.until(engine).await? else {
            return Ok(Exit::Interrupted);
        };
        drive(
            &engine,
            opening,
            input,
            args.output_format,
            structured,
            &mut Output::new(std::io::stdout().lock()),
            interrupt,
        )
        .await?
        .tell()
    })
}

fn command(body: Command) -> ClientCommand {
    ClientCommand::new(SystemIdGen.next_id::<ModelCommandId>().to_string(), body)
}

fn rejection(error: &Rejection) -> anyhow::Error {
    anyhow!("{}: {}", error.command, error.error.message)
}

/// The error of a new session that the engine refused. The engine names no file,
/// because a client can get the same error, so this names the project's data
/// directory if the storage failed.
fn refused_start(refused: &Rejection, project: &ProjectDataPaths) -> anyhow::Error {
    let error = rejection(refused);
    if refused.error.kind == ErrorKind::Storage {
        error.context(format!("starting a session in {}", project.dir().display()))
    } else {
        error
    }
}

/// What [`drive`] leaves to say on standard error.
struct Driven {
    /// Why the turn failed, unless a notice has already said it.
    failure: Option<String>,
    /// The exit code, or why the command could not finish its output.
    exit: Result<Exit>,
}

impl Driven {
    /// A run that ended before it had a turn.
    const fn interrupted() -> Self {
        Self {
            failure: None,
            exit: Ok(Exit::Interrupted),
        }
    }

    /// Says why the turn failed, also if the output failed after it. The two
    /// have different causes, so each has a message of its own (#1507).
    fn tell(self) -> Result<Exit> {
        if let Some(message) = &self.failure {
            show_error(message);
        }
        self.exit
    }
}

/// Opens the session. Returns the position after which its events are new.
async fn open(engine: &Engine, opening: Opening) -> Result<(SessionHandle, Seq)> {
    Ok(match opening {
        Opening::New { controls, project } => (
            engine
                .open(command(Command::StartSession {
                    cwd: None,
                    controls,
                }))
                .await
                .map_err(|e| refused_start(&e, &project))?,
            Seq::ZERO,
        ),
        Opening::Resume(session) => {
            let handle = engine
                .open(command(Command::ResumeSession { session }))
                .await
                .map_err(|e| {
                    // The engine maps lease contention to InvalidCommand.
                    // Recover just that canonical refusal without testing
                    // or acquiring the lease a second time (#1647).
                    let active = verona_store::sessions::SessionError::ActiveWriter(session);
                    if e.error.kind == ErrorKind::InvalidCommand
                        && e.error.message == active.to_string()
                    {
                        anyhow::Error::new(active).context(e.command)
                    } else {
                        rejection(&e)
                    }
                })?;
            let head = handle.reader().offload(SessionReader::head).await?;
            (handle, head)
        }
    })
}

async fn drive(
    engine: &Engine,
    opening: Opening,
    input: RunInput,
    format: OutputFormat,
    require_structured: bool,
    out: &mut Output<impl Write>,
    interrupt: &mut Interrupt,
) -> Result<Driven> {
    let Some((handle, after)) = interrupt.until(open(engine, opening)).await? else {
        return Ok(Driven::interrupted());
    };
    let session = handle.id();
    let is_command = matches!(&input, RunInput::Command { .. });
    let reader = handle.reader();
    let mut stream = reader.subscribe(after).await?;
    // Submitting reads the prompt's attachments, which can be URLs. If the
    // turn has just started when Ctrl-C comes, it is cut off as by a crash,
    // and resuming the session settles it.
    let submit = async {
        let submitted = handle.submit(command(input.into_command(session))).await;
        submitted.map_err(|e| rejection(&e))
    };
    if interrupt.until(submit).await?.is_none() {
        return Ok(Driven::interrupted());
    }
    let mut shown = Shown::default();
    let done = async {
        let turn = async {
            tokio::select! {
                result = handle.wait_idle() => Ok(result),
                () = interrupt.pressed() => {
                    let receipt = handle.submit(command(Command::Interrupt {session})).await;
                    // A completed turn can race the signal. Its existing
                    // outcome decides the exit code in that case.
                    if let Err(err) = receipt && err.error.kind != ErrorKind::InvalidCommand {
                        return Err(rejection(&err));
                    }
                    Ok(handle.wait_idle().await)
                }
            }
        };
        tokio::pin!(turn);
        loop {
            tokio::select! {
                result = &mut turn => return result,
                event = stream.next() => {
                    let event = event.context("session stream closed before turn completion")??;
                    unless_shown(session, render_event(&event,format,out,&mut shown))?;
                }
            }
        }
    }
    .await;
    let done = match done {
        Ok(outcome) => outcome,
        Err(error) => {
            // A pipe can close while the writer is still running. Let it
            // record cancellation and finish the outstanding tool group.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the lost output is the error to report, whether or not the turn can still be interrupted"
            )]
            let _ = handle.submit(command(Command::Interrupt { session })).await;
            // The turn can have failed before the interruption. One without a
            // recorded result has no reason to add to this error.
            let mut ended = Ended::new(handle.wait_idle().await).ok();
            // If the session cannot be read here, the lost output is still
            // the error to report.
            if is_command
                && let Some(turn) = &mut ended
                && let Ok(result) = reader.offload(command_result).await
                && turn.lacks(&result)
            {
                *turn = Ended::incomplete();
            }
            return Ok(Driven {
                failure: ended.and_then(|ended| ended.unnoticed(&shown)),
                exit: Err(error),
            });
        }
    };
    let mut ended = Ended::new(done)?;
    let finished = async {
        let command_result = if is_command {
            reader.offload(command_result).await?
        } else {
            CommandResult::Plain
        };
        let incomplete = ended.lacks(&command_result);
        if incomplete {
            ended = Ended::incomplete();
        }
        drop(handle);
        while let Some(event) = stream.next().await {
            unless_shown(session, render_event(&event?, format, out, &mut shown))?;
        }
        let final_text = match shown.reply.take() {
            Some(reply) if !incomplete => reader.offload(move |r| reply.visible_text(r)).await?,
            _ => String::new(),
        };
        let result = render_result(
            session,
            &ended,
            format,
            require_structured,
            command_result,
            final_text,
            out,
        );
        unless_shown(session, result)
    }
    .await;
    Ok(Driven {
        exit: finished.map(|()| ended.exit),
        failure: ended.unnoticed(&shown),
    })
}

/// How the turn ended.
struct Ended {
    exit: Exit,
    /// The `status` of the JSON result.
    status: &'static str,
    /// Why the turn failed.
    error: Option<String>,
    structured_output: Option<serde_json::Value>,
}

impl Ended {
    fn new(done: Result<Option<RunOutcome>, ErrorInfo>) -> Result<Self> {
        let mut structured_output = None;
        let (exit, status, error) = match done {
            Ok(Some(outcome)) => match outcome.stop {
                LoopStop::EndTurn => {
                    structured_output = outcome.structured_output;
                    (Exit::Success, "completed", None)
                }
                LoopStop::Interrupted => (Exit::Interrupted, "interrupted", None),
                LoopStop::Stopped(reason) => (
                    Exit::Failure,
                    "stopped",
                    Some(format!("model stopped: {reason:?}")),
                ),
                LoopStop::BudgetLimit(reason) => {
                    (Exit::Failure, "budget_limit", Some(reason.to_string()))
                }
                LoopStop::IterationLimit => (
                    Exit::Failure,
                    "iteration_limit",
                    Some("iteration limit reached".to_owned()),
                ),
            },
            Ok(None) => bail!("turn finished without a recorded result"),
            Err(error) => (Exit::Failure, "failed", Some(error.message)),
        };
        Ok(Self {
            exit,
            status,
            error,
            structured_output,
        })
    }

    /// Whether the turn completed, but its command has no validated result.
    fn lacks(&self, result: &CommandResult) -> bool {
        self.exit == Exit::Success && matches!(result, CommandResult::Incomplete)
    }

    /// A completed turn of a command that has no validated result, which is a
    /// failure.
    fn incomplete() -> Self {
        Self {
            exit: Exit::Failure,
            status: "incomplete",
            error: Some("The command ended without a validated scope result.".to_owned()),
            structured_output: None,
        }
    }

    /// Why the turn failed, unless a notice has said it. The journal keeps a
    /// notice with the reason why a budget stopped the turn, and the turn ends
    /// with the same text.
    fn unnoticed(self, shown: &Shown) -> Option<String> {
        self.error.filter(|error| !shown.notices.contains(error))
    }
}

/// Names the session in the error if the run could not write its output. The
/// session has recorded the turn, or the part of it before an interruption.
fn unless_shown(session: SessionId, shown: Result<()>) -> Result<()> {
    shown_after(format_args!("saved session {session}"), "its output", shown)
}

fn show_error(message: &str) {
    // A provider or a file can supply part of the message, and nothing here
    // tells its line breaks from those of Verona, as in the list of an
    // output schema's violations. So all of them show as `\n` (#1404).
    tell("run", Escaped::line(message));
}

enum CommandResult {
    Plain,
    Incomplete,
    Valid(serde_json::Value),
}

fn command_result(reader: &SessionReader) -> Result<CommandResult> {
    use verona_model::{outcome::ContractResult, refs::ActorRef};
    let state = reader.state()?;
    let Some(scope) = state
        .scopes
        .scopes()
        .find(|s| matches!(s.goal_authority(), ActorRef::Command { .. }))
    else {
        return Ok(CommandResult::Plain);
    };
    for outcome in state
        .attempts
        .attempts()
        .filter(|a| a.scope_id == scope.id())
        .filter_map(|a| state.context.closure(a.id)?.outcome_id)
        .filter_map(|id| state.context.outcome(id))
    {
        if outcome.contract_check.as_ref().is_some_and(|check| {
            check.result == ContractResult::Met
                && Some(check.contract_ref) == scope.outcome_contract_ref()
        }) && let Some(reference) = outcome.structured_ref
        {
            return Ok(CommandResult::Valid(serde_json::from_slice(
                &reader.object(reference)?.bytes,
            )?));
        }
    }
    Ok(CommandResult::Incomplete)
}

/// Writes the result of the turn to standard output.
fn render_result(
    session: SessionId,
    ended: &Ended,
    format: OutputFormat,
    require_structured: bool,
    command_result: CommandResult,
    mut final_text: String,
    out: &mut Output<impl Write>,
) -> Result<()> {
    let structured_output = ended.structured_output.as_ref();
    if require_structured && structured_output.is_none() {
        final_text.clear();
    }
    match format {
        OutputFormat::Text if require_structured => {
            if let Some(value) = structured_output {
                write_json(out, value)?;
            }
        }
        OutputFormat::Text if !final_text.is_empty() => {
            out.write_original(final_text.as_bytes())?;
        }
        OutputFormat::Json => {
            let mut result = json!({
                "session":session,"status":ended.status,"text":final_text,"error":ended.error
            });
            if let Some(value) = structured_output {
                result["structured_output"] = value.clone();
            }
            if let CommandResult::Valid(value) = command_result {
                result["command_result"] = value;
            }
            write_json(out, &result)?;
        }
        OutputFormat::Text | OutputFormat::StreamJson => {}
    }
    out.flush()?;
    Ok(())
}

/// What the text and JSON formats keep from the events they have seen.
#[derive(Default)]
struct Shown {
    /// The candidate for the final reply.
    reply: Option<Reply>,
    /// The notices on standard error.
    notices: Vec<String>,
}

/// The only candidate for final output is the latest invocation's reply.
/// The full event stream also contains intermediate and internal responses.
struct Reply {
    seq: Seq,
    id: EventId,
    invocation: InvocationId,
    text: String,
}

impl Reply {
    // Read just the candidate's receipt after draining the stream. Ordinary
    // replies belong to their invocation alone. Tool summaries and pressure
    // handoffs additionally name their owning operation or policy.
    fn visible_text(self, reader: &SessionReader) -> Result<String> {
        if visible_invocation(reader, self.seq, self.id, self.invocation)? {
            Ok(self.text)
        } else {
            Ok(String::new())
        }
    }
}

fn visible_invocation(
    reader: &SessionReader,
    seq: Seq,
    id: EventId,
    invocation: InvocationId,
) -> Result<bool> {
    let after = Seq::new(seq.get().saturating_sub(1));
    let rows = reader.events(after, seq)?;
    let owner = rows
        .first()
        .filter(|row| row.id == id)
        .and_then(|row| row.attribution.as_ref())
        .filter(|owner| owner.invocation_id == Some(invocation))
        .context("missing final invocation receipt")?;
    Ok(owner.operation_id.is_none()
        && owner.policy_id != Some(verona_context::compaction::policy()))
}

fn reply_text(output: &[OutputPart]) -> Option<String> {
    let mut text = String::new();
    for part in output {
        match part {
            OutputPart::Text { text: fragment } => text.push_str(fragment),
            // The loop runs local tools before asking for a final answer,
            // even if their invocation also contained text.
            OutputPart::ToolCall { .. } => return None,
            _ => {}
        }
    }
    (!text.is_empty()).then_some(text)
}

/// Writes the event as a line of stream JSON. In the other formats it keeps
/// the candidate for the final reply and shows a notice to the person, whether
/// it is live or the journal keeps it.
fn render_event(
    event: &ClientEvent,
    format: OutputFormat,
    out: &mut impl Write,
    shown: &mut Shown,
) -> Result<()> {
    if format == OutputFormat::StreamJson {
        write_json(out, event)?;
        out.flush()?;
        return Ok(());
    }
    match event {
        ClientEvent::Durable(event) => match &event.event {
            Durable::InvocationStarted { .. } => shown.reply = None,
            Durable::InvocationFinished {
                invocation, output, ..
            } => {
                shown.reply = reply_text(output).map(|text| Reply {
                    seq: event.seq,
                    id: event.id,
                    invocation: *invocation,
                    text,
                });
            }
            Durable::Notice(notice) => show_notice(notice, shown),
            _ => {}
        },
        ClientEvent::Ephemeral(event) => {
            if let Ephemeral::Notice(notice) = &event.event {
                show_notice(notice, shown);
            }
        }
        ClientEvent::Rejected(_) => {}
    }
    Ok(())
}

fn show_notice(notice: &Notice, shown: &mut Shown) {
    tell("run", Escaped::line(&notice.text));
    shown.notices.push(notice.text.clone());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use verona_commands::{
        discover::{LocatedCommand, Origin},
        registry::Registry,
    };
    use verona_config::paths::StorageLayout;
    use verona_core::{
        api::EngineBuilder,
        r#loop::{LoopConfig, LoopSetup},
        prepare::{ModelConfig, RequestPreamble},
    };
    use verona_model::session::{ProjectBasis, SessionProjectAssigned};
    use verona_provider::{
        adapter::Credentials,
        error::{ErrorDetail, ProviderError},
    };
    use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
    use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
    use verona_tools::registry::ToolRegistry;

    proptest::proptest! {
        #[test]
        fn any_local_tool_call_makes_the_whole_response_intermediate(
            before in ".{0,40}", after in ".{0,40}", position in 0usize..=4
        ) {
            let expected = format!("{before}{after}");
            let mut parts = vec![
                OutputPart::Text { text: before },
                OutputPart::Reasoning { text: "hidden".into(), redacted: false },
                OutputPart::Other { block_type: "server_tool_call".into() },
                OutputPart::Text { text: after },
            ];
            proptest::prop_assert_eq!(reply_text(&parts), (!expected.is_empty()).then_some(expected));
            parts.insert(position, OutputPart::ToolCall {
                call: "c1".into(), tool: "read".into(), arguments: json!({}),
            });
            proptest::prop_assert_eq!(reply_text(&parts), None);
        }
    }

    async fn scripted_output(
        script: Script,
        format: OutputFormat,
        limit: usize,
    ) -> (Exit, Vec<u8>) {
        let root = tempfile::tempdir().unwrap();
        let paths = project_paths(root.path());
        let provider = Arc::new(ScriptedProvider::new(script));
        let engine = scripted_engine(&paths, &provider, limit, ToolRegistry::new()).build();
        let mut bytes = vec![];
        let driven = drive(
            &engine,
            Opening::New {
                controls: vec![],
                project: paths,
            },
            RunInput::Message(vec![InputPart::text("scripted input")]),
            format,
            false,
            &mut Output::for_test(&mut bytes, false),
            &mut Interrupt::never(),
        )
        .await
        .unwrap();
        provider.assert_finished();
        drop(engine);
        root.close().unwrap();
        (driven.exit.unwrap(), bytes)
    }

    pub(super) fn project_paths(root: &std::path::Path) -> ProjectDataPaths {
        StorageLayout::under_home(root)
            .project_data_by_id("test".into())
            .unwrap()
    }

    pub(super) fn scripted_engine(
        paths: &ProjectDataPaths,
        provider: &Arc<ScriptedProvider>,
        limit: usize,
        tools: ToolRegistry,
    ) -> EngineBuilder {
        let store = Arc::new(ProjectStore::open(paths.dir(), Arc::new(ModelIndexer)).unwrap());
        let project = SessionProjectAssigned {
            project_id: paths.id().clone(),
            basis: ProjectBasis::Declared,
            working_directory: None,
            source: None,
        };
        let setup = LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(provider),
            credentials: Credentials::None,
            preamble: RequestPreamble::assemble(
                &verona_prompt::system::SystemPrompt { blocks: vec![] },
                &tools,
            ),
            tools: Arc::new(tools),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("script"))
                .with_max_iterations(std::num::NonZeroUsize::new(limit).unwrap()),
        };
        EngineBuilder::new(store, project, setup.with_scope_tools().unwrap())
    }

    /// An output that fails on the first event, but not before the turn has
    /// ended. The model answers only once this output has the event.
    struct LostEvent {
        waiting_model: Option<std::sync::mpsc::Sender<()>>,
        session: SessionHandle,
    }

    impl Write for LostEvent {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            self.waiting_model = None;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the test waits for the end of the turn, whatever it is"
            )]
            let _ = futures::executor::block_on(self.session.wait_idle());
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Drives `input` with stream JSON through a [`LostEvent`]. The model gives
    /// `turn` once the event is lost. Returns why the turn failed.
    async fn failure_after_a_lost_event(input: RunInput, turn: Turn) -> Option<String> {
        let (waiting_model, model) = std::sync::mpsc::channel::<()>();
        let model = std::sync::Mutex::new(model);
        let shown = Matcher::new("a request after the first event", move |_| {
            model.lock().unwrap().recv().is_err()
        });
        let provider = Arc::new(ScriptedProvider::new(
            Script::new().turn(turn.expect(shown)),
        ));
        let mut commands = Registry::new();
        let path = std::path::PathBuf::from("review.md");
        let review = "---\ndescription: Review\nresult_contract: {type: boolean}\n---\nReview.";
        commands
            .register_file(LocatedCommand {
                command: verona_commands::command::Command::parse(&path, review).unwrap(),
                path,
                origin: Origin::Project,
            })
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = project_paths(root.path());
        let engine = scripted_engine(&paths, &provider, 1, ToolRegistry::new())
            .with_commands(commands)
            .build();
        let start = Command::StartSession {
            cwd: None,
            controls: vec![],
        };
        let session = engine.open(command(start)).await.unwrap();
        let id = session.id();
        let out = LostEvent {
            waiting_model: Some(waiting_model),
            session,
        };
        let driven = drive(
            &engine,
            Opening::Resume(id),
            input,
            OutputFormat::StreamJson,
            false,
            &mut Output::for_test(out, false),
            &mut Interrupt::never(),
        )
        .await
        .unwrap();
        provider.assert_finished();
        let error = format!("{:#}", driven.exit.unwrap_err());
        let lost = format!("saved session {id}, but could not show its output: ");
        assert!(error.starts_with(&lost), "{error}");
        driven.failure
    }

    // The output blocks the test's own thread, so the turn needs another one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_event_does_not_hide_why_the_turn_failed() {
        let message = || RunInput::Message(vec![InputPart::text("scripted input")]);
        let refusal = ProviderError::InvalidRequest(ErrorDetail::new("fixture refusal"));
        let failure = failure_after_a_lost_event(message(), Turn::error(refusal)).await;
        let failure = failure.expect("why the turn failed");
        assert!(failure.contains("fixture refusal"), "{failure}");

        // A turn that completed has nothing to add, unless it is a command
        // without its result.
        let answer = || Turn::new().text("Done.");
        assert_eq!(failure_after_a_lost_event(message(), answer()).await, None);
        let review = RunInput::Command {
            name: "review".parse().unwrap(),
            arguments: vec![],
            grants: vec![],
        };
        let failure = failure_after_a_lost_event(review, answer()).await;
        let failure = failure.expect("why the command failed");
        assert!(failure.contains("without a validated"), "{failure}");
    }

    fn mixed_tool_call() -> Script {
        Script::new().turn(
            Turn::new()
                .expect(Matcher::contains_text("scripted input"))
                .text("I will check.")
                .tool_call("c1", "unknown", json!({})),
        )
    }

    #[tokio::test]
    async fn tool_narration_is_never_the_reply_at_a_limit_or_before_an_empty_answer() {
        let (exit, bytes) = scripted_output(mixed_tool_call(), OutputFormat::Json, 1).await;
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(exit, Exit::Failure);
        assert_eq!(value["status"], "iteration_limit");
        assert_eq!(value["text"], "");

        let empty = mixed_tool_call().turn(Turn::new().expect(Matcher::tool_result("c1")));
        let (exit, bytes) = scripted_output(empty, OutputFormat::Text, 2).await;
        assert_eq!(exit, Exit::Success);
        assert_eq!(bytes, b"");
    }

    #[tokio::test]
    async fn scripted_model_drives_the_cli_stream_through_two_invocations() {
        let script = mixed_tool_call().turn(
            Turn::new()
                .expect(Matcher::tool_result("c1"))
                .text("Script finished."),
        );
        let (exit, bytes) = scripted_output(script, OutputFormat::StreamJson, 2).await;
        assert_eq!(exit, Exit::Success);
        let rows: Vec<ClientEvent> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(rows.iter().any(|e| e.kind() == "tool_call_finished"));
        let mut answers = rows.iter().filter_map(|e| {
            if let ClientEvent::Durable(row) = e
                && let Durable::InvocationFinished { output, .. } = &row.event
            {
                Some(output.as_slice())
            } else {
                None
            }
        });
        assert!(
            matches!(answers.next(), Some([OutputPart::Text { text }, OutputPart::ToolCall { .. }]) if text == "I will check.")
        );
        assert!(
            matches!(answers.next(), Some([OutputPart::Text { text }]) if text == "Script finished.")
        );
        assert!(answers.next().is_none());
        assert_eq!(rows.last().unwrap().kind(), "invocation_finished");
    }
}
