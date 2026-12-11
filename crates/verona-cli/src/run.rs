//! Headless prompt execution and streaming output (#118).

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use serde_json::json;
use std::{
    future::Future,
    io::{Read, Write},
};
use verona_core::{api::Engine, r#loop::LoopStop};
use verona_model::id::{CommandId as ModelCommandId, IdGen, Seq, SystemIdGen};
use verona_protocol::{
    command::{ClientCommand, Command, Control, InputPart},
    event::{ClientEvent, Durable, OutputPart, Rejection},
};

use crate::{
    Exit,
    args::{LoggingArgs, OutputFormat, PromptSource, RunArgs},
};
mod setup;

pub(crate) fn run(args: &RunArgs, logging: &LoggingArgs) -> Result<Exit> {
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (engine, controls) = setup::engine(args, logging)?;
        drive(
            &engine,
            controls,
            prompt,
            args.output_format,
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
    controls: Vec<Control>,
    prompt: String,
    format: OutputFormat,
    out: &mut impl Write,
    interrupt: impl Future<Output = std::io::Result<()>>,
) -> Result<Exit> {
    let handle = engine
        .open(command(Command::StartSession {
            cwd: None,
            controls,
        }))
        .map_err(|e| rejection(&e))?;
    let session = handle.id();
    let mut stream = handle.reader().subscribe(Seq::ZERO)?;
    handle
        .submit(command(Command::SendMessage {
            session,
            content: vec![InputPart::text(prompt)],
        }))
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
    drop(handle);
    while let Some(event) = stream.next().await {
        render_event(&event?, format, out, &mut final_text)?;
    }
    let (exit, status, error) = match done {
        Ok(Some(outcome)) => match outcome.stop {
            LoopStop::EndTurn
            | LoopStop::Stopped(verona_provider::event::StopReason::StopSequence { .. }) => {
                (Exit::Success, "completed", None)
            }
            LoopStop::Interrupted => (Exit::Interrupted, "interrupted", None),
            LoopStop::Stopped(reason) => (
                Exit::Failure,
                "stopped",
                Some(format!("model stopped: {reason:?}")),
            ),
            LoopStop::IterationLimit => (
                Exit::Failure,
                "iteration_limit",
                Some("iteration limit reached".to_owned()),
            ),
        },
        Ok(None) => bail!("turn finished without a recorded result"),
        Err(error) => (Exit::Failure, "failed", Some(error.message)),
    };
    match format {
        OutputFormat::Text if !final_text.is_empty() => {
            writeln!(out, "{final_text}")?;
        }
        OutputFormat::Json => {
            serde_json::to_writer(
                &mut *out,
                &json!({"session":session,"status":status,"text":final_text,"error":error}),
            )?;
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
