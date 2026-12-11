//! Headless prompt execution and streaming output (#118).

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use serde_json::json;
use std::{
    future::Future,
    io::{Read, Write},
};
use verona_core::{
    api::Engine,
    r#loop::{LoopStop, RunOutcome},
};
use verona_model::id::{CommandId as ModelCommandId, IdGen, Seq, SessionId, SystemIdGen};
use verona_protocol::{
    command::{ClientCommand, Command, Control, InputPart},
    event::{ClientEvent, Durable, ErrorInfo, OutputPart, Rejection},
};

use crate::{
    Exit,
    args::{LoggingArgs, OutputFormat, PromptSource, RunArgs},
};
mod profiles;
mod setup;

enum RunInput {
    Message(Vec<InputPart>),
    Command {
        name: String,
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
                name,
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
        command: None,
        command_arguments: vec![],
        command_grants: vec![],
        role: None,
        model: None,
        output_format: if json {
            OutputFormat::Json
        } else {
            OutputFormat::Text
        },
        output_schema: None,
        attachments: vec![],
        schema_retries: None,
        cwd: Some(cwd),
        permission_mode: None,
        config: Vec::new(),
    };
    execute(&args, logging, Some(session))
}

pub(super) enum Opening {
    New(Vec<Control>),
    Resume(SessionId),
}

fn execute(args: &RunArgs, logging: &LoggingArgs, existing: Option<SessionId>) -> Result<Exit> {
    let input = input(args)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (engine, opening, structured) = setup::engine(args, logging, existing)?;
        drive(
            &engine,
            opening,
            input,
            args.output_format,
            structured,
            &mut std::io::stdout().lock(),
            tokio::signal::ctrl_c(),
        )
        .await
    })
}

fn command(body: Command) -> ClientCommand {
    ClientCommand::new(SystemIdGen.next_id::<ModelCommandId>().to_string(), body)
}

fn rejection(error: &Rejection) -> anyhow::Error {
    anyhow!("{}: {}", error.command, error.error.message)
}

async fn drive(
    engine: &Engine,
    opening: Opening,
    input: RunInput,
    format: OutputFormat,
    require_structured: bool,
    out: &mut impl Write,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<Exit> {
    let (handle, after) = match opening {
        Opening::New(controls) => (
            engine
                .open(command(Command::StartSession {
                    cwd: None,
                    controls,
                }))
                .map_err(|e| rejection(&e))?,
            Seq::ZERO,
        ),
        Opening::Resume(session) => {
            let handle = engine
                .open(command(Command::ResumeSession { session }))
                .map_err(|e| rejection(&e))?;
            let head = handle.reader().head()?;
            (handle, head)
        }
    };
    let session = handle.id();
    let is_command = matches!(&input, RunInput::Command { .. });
    let mut stream = handle.reader().subscribe(after)?;
    handle
        .submit(command(input.into_command(session)))
        .await
        .map_err(|e| rejection(&e))?;
    let mut final_text = String::new();
    let done = async {
        let turn = async {
            tokio::select! {
                result = handle.wait_idle() => Ok(result),
                signal = interrupt => {
                    signal.context("listening for Ctrl-C")?;
                    let receipt = handle.submit(command(Command::Interrupt {session})).await;
                    // A completed turn can race the signal. Its existing
                    // outcome decides the exit code in that case.
                    if let Err(err) = receipt && err.error.kind != verona_protocol::event::ErrorKind::InvalidCommand {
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
                    render_event(&event,format,out,&mut final_text)?;
                }
            }
        }
    }.await;
    let done = match done {
        Ok(outcome) => outcome,
        Err(error) => {
            // A pipe can close while the writer is still running. Let it
            // record cancellation and finish the outstanding tool group.
            let _ = handle.submit(command(Command::Interrupt { session })).await;
            let _ = handle.wait_idle().await;
            return Err(error);
        }
    };
    let command_result = if is_command {
        command_result(&handle.reader())?
    } else {
        CommandResult::Plain
    };
    drop(handle);
    while let Some(event) = stream.next().await {
        render_event(&event?, format, out, &mut final_text)?;
    }
    render_result(
        session,
        done,
        format,
        require_structured,
        command_result,
        final_text,
        out,
    )
}

enum CommandResult {
    Plain,
    Incomplete,
    Valid(serde_json::Value),
}

fn command_result(reader: &verona_core::api::SessionReader) -> Result<CommandResult> {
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

fn render_result(
    session: SessionId,
    done: Result<Option<RunOutcome>, ErrorInfo>,
    format: OutputFormat,
    require_structured: bool,
    command_result: CommandResult,
    mut final_text: String,
    out: &mut impl Write,
) -> Result<Exit> {
    let mut structured_output = None;
    let (exit, status, error) = match done {
        Ok(Some(outcome)) => match outcome.stop {
            LoopStop::EndTurn
            | LoopStop::Stopped(verona_provider::event::StopReason::StopSequence { .. }) => {
                if matches!(command_result, CommandResult::Incomplete) {
                    final_text.clear();
                    (
                        Exit::Failure,
                        "incomplete",
                        Some("The command ended without a validated scope result.".to_owned()),
                    )
                } else {
                    structured_output = outcome.structured_output;
                    (Exit::Success, "completed", None)
                }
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
    if require_structured && structured_output.is_none() {
        final_text.clear();
    }
    match format {
        OutputFormat::Text if require_structured => {
            if let Some(value) = structured_output {
                writeln!(out, "{value}")?;
            }
        }
        OutputFormat::Text if !final_text.is_empty() => {
            writeln!(out, "{final_text}")?;
        }
        OutputFormat::Json => {
            let mut result =
                json!({"session":session,"status":status,"text":final_text,"error":error});
            if let Some(value) = structured_output {
                result["structured_output"] = value;
            }
            if let CommandResult::Valid(value) = command_result {
                result["command_result"] = value;
            }
            serde_json::to_writer(&mut *out, &result)?;
            writeln!(out)?;
        }
        OutputFormat::Text | OutputFormat::StreamJson => {}
    }
    out.flush()?;
    if let Some(message) = error {
        eprintln!("verona run: {message}");
    }
    Ok(exit)
}

fn render_event(
    event: &ClientEvent,
    format: OutputFormat,
    out: &mut impl Write,
    final_text: &mut String,
) -> Result<()> {
    if format == OutputFormat::StreamJson {
        serde_json::to_writer(&mut *out, event)?;
        writeln!(out)?;
        out.flush()?;
    }
    if let ClientEvent::Durable(event) = event
        && let Durable::InvocationFinished { output, .. } = &event.event
    {
        final_text.clear();
        for part in output {
            if let OutputPart::Text { text } = part {
                final_text.push_str(text);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use verona_core::{
        api::EngineBuilder,
        r#loop::{LoopConfig, LoopSetup},
        prepare::{ModelConfig, RequestPreamble},
    };
    use verona_model::{
        id::SessionId,
        session::{ProjectBasis, SessionProjectAssigned},
    };
    use verona_provider::adapter::Credentials;
    use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
    use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
    use verona_tools::registry::ToolRegistry;

    #[tokio::test]
    async fn scripted_model_drives_the_cli_stream_through_two_invocations() {
        let root = std::env::temp_dir().join(format!(
            "verona-run-scripted-{}",
            SystemIdGen.next_id::<SessionId>()
        ));
        let store = Arc::new(ProjectStore::open(&root, Arc::new(ModelIndexer)).unwrap());
        let provider = Arc::new(ScriptedProvider::new(
            Script::new()
                .turn(
                    Turn::new()
                        .expect(Matcher::contains_text("scripted input"))
                        .tool_call("c1", "unknown", json!({})),
                )
                .turn(
                    Turn::new()
                        .expect(Matcher::tool_result("c1"))
                        .text("Script finished."),
                ),
        ));
        let project = SessionProjectAssigned {
            project_id: "test".into(),
            basis: ProjectBasis::Declared,
            working_directory: None,
            source: None,
        };
        let setup = LoopSetup {
            adapter: provider.clone(),
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble: RequestPreamble::default(),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("script")),
        };
        let engine = EngineBuilder::new(store, project, setup).build();
        let mut bytes = vec![];
        let exit = drive(
            &engine,
            Opening::New(vec![]),
            RunInput::Message(vec![InputPart::text("scripted input")]),
            OutputFormat::StreamJson,
            false,
            &mut bytes,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(exit, Exit::Success);
        provider.assert_finished();
        let rows: Vec<ClientEvent> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            rows.iter()
                .filter(|e| e.kind() == "invocation_finished")
                .count(),
            2
        );
        assert!(rows.iter().any(|e| e.kind() == "tool_call_finished"));
        assert!(
            matches!(rows.last(),Some(ClientEvent::Durable(row)) if matches!(&row.event,Durable::InvocationFinished {output,..} if matches!(output.as_slice(),[OutputPart::Text{text}] if text=="Script finished.")))
        );
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }
}
