//! Own a runtime guest until confirmed teardown, even on cancellation (#189).

use std::{future, time::Duration};

use tokio::sync::oneshot::{self, error::TryRecvError};
use tokio::time::Instant;

use super::{backend, command::Commands};
use crate::{
    env::{CancelSignal, EnvResult},
    output::{CaptureMode, CapturedOutput, CapturedStreams},
    process::{self, CommandSpec, Outcome, ProcessExit, ProcessOutput},
};
use verona_types::error::ErrorChain;

pub(super) async fn run(commands: Commands, cancel: CancelSignal<'_>) -> EnvResult<ProcessOutput> {
    // The caller can abandon the future at any await. The owner keeps running
    // on the runtime and treats a dropped sender just like cancellation.
    let (stop, stopped) = oneshot::channel();
    #[expect(
        clippy::disallowed_methods,
        reason = "the owner has to finish the guest's teardown after its caller is dropped"
    )]
    let mut owner = tokio::spawn(lifecycle(commands, stopped));
    let joined = tokio::select! {
        result = &mut owner => result,
        () = cancel => {
            drop(stop);
            owner.await
        }
    };
    joined.map_err(|e| backend(format!("guest owner stopped: {e}")))?
}

async fn lifecycle(
    mut commands: Commands,
    mut stopped: oneshot::Receiver<()>,
) -> EnvResult<ProcessOutput> {
    let started = Instant::now();
    if stopped.try_recv() != Err(TryRecvError::Empty) {
        return Ok(skipped(
            &commands.execute,
            Outcome::Cancelled,
            started.elapsed(),
        ));
    }

    // Finish creation before teardown. Killing just the CLI while a daemon
    // is still creating a guest can leave the embedded command running.
    let created = process::run(&commands.create, future::pending()).await;
    let result = match created {
        Ok(output) if output.success() => {
            execute(&mut commands.execute, stopped, started.elapsed()).await
        }
        Ok(output) => Err(backend(format!(
            "guest creation failed ({:?}, {:?})",
            output.outcome, output.exit
        ))),
        Err(err) => Err(err.into()),
    };

    // A failed launcher can still leave a guest registered at the daemon.
    // Creation and removal address the same fresh, host-generated UUID.
    if !remove(&commands).await {
        let failure = match &result {
            Ok(_) => "guest removal failed".to_owned(),
            Err(err) => format!("{}, guest removal unconfirmed", ErrorChain::new(err)),
        };
        return Err(backend(format!("{failure} ({})", commands.name)));
    }
    let mut output = result?;
    output.duration = started.elapsed();
    Ok(output)
}

// The daemon may still be detaching a cancelled command or briefly
// unavailable. Only teardown of the same named guest is safe to repeat.
async fn remove(commands: &Commands) -> bool {
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if process::run(&commands.remove, future::pending())
            .await
            .is_ok_and(|output| output.success())
        {
            return true;
        }
    }
    // Docker can finish removal after the CLI timed out. In that case
    // the retry also fails because the guest no longer exists. Check
    // running AND stopped containers. A failed lookup proves nothing.
    let Some(list) = &commands.list_guest else {
        return false;
    };
    process::run(list, future::pending())
        .await
        .is_ok_and(|output| {
            output.success()
                && matches!(&output.output, CapturedStreams::Separate { stdout, stderr }
            if stdout.total_bytes() == 0 && stderr.total_bytes() == 0)
        })
}

async fn execute(
    command: &mut CommandSpec,
    mut stopped: oneshot::Receiver<()>,
    elapsed: Duration,
) -> EnvResult<ProcessOutput> {
    if stopped.try_recv() != Err(TryRecvError::Empty) {
        return Ok(skipped(command, Outcome::Cancelled, elapsed));
    }
    if let Some(budget) = command.timeout.as_mut() {
        *budget = budget.saturating_sub(elapsed);
        if budget.is_zero() {
            return Ok(skipped(command, Outcome::TimedOut, elapsed));
        }
    }
    Ok(process::run(command, async {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a dropped sender stops the command too"
        )]
        let _ = stopped.await;
    })
    .await?)
}

fn skipped(command: &CommandSpec, outcome: Outcome, duration: Duration) -> ProcessOutput {
    let output = match command.capture {
        CaptureMode::Combined => CapturedStreams::Combined(CapturedOutput::default()),
        CaptureMode::Separate => CapturedStreams::Separate {
            stdout: CapturedOutput::default(),
            stderr: CapturedOutput::default(),
        },
    };
    ProcessOutput {
        outcome,
        exit: ProcessExit::Unknown,
        output,
        duration,
    }
}
