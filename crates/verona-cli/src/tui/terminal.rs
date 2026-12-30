//! The one fullscreen terminal and its input stream (#1633).
//!
//! Install signal listeners before changing modes. Stop writing frames and
//! restore the terminal before returning an error to CLI dispatch.

use std::{
    io::{self, IsTerminal},
    panic::{self, AssertUnwindSafe},
};

use anyhow::{Context, Result, bail, ensure};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        EventStream,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::FutureExt;
use ratatui::{Terminal, backend::CrosstermBackend};

use crate::{
    Exit,
    args::{LoggingArgs, TuiArgs},
    runtime,
};

pub(super) type Screen = Terminal<CrosstermBackend<io::Stdout>>;

pub(crate) fn run(args: &TuiArgs, logging: &LoggingArgs) -> Result<Exit> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "standard input and output must both be terminals"
    );
    // Install the strict policy before any service can log. Keep the
    // subscriber lazy until a deliberate Start, as in the server.
    verona_log::install_strict()?;
    runtime::run(async |interrupt| {
        let stop = stop_signal()?;
        on_screen(async {
            let mut screen = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            super::drive(
                args,
                logging,
                &mut screen,
                EventStream::new(),
                interrupt,
                stop,
            )
            .await
        })
        .await
    })
}

async fn on_screen(task: impl Future<Output = Result<Exit>> + Send) -> Result<Exit> {
    // A panic hook runs before Drop, even for a panic caught by a task.
    // A payload can quote private text. Keep the whole command quiet until
    // we can report its failure on the ordinary CLI path.
    let previous = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let result = AssertUnwindSafe(async {
        let guard = Modes::enter()?;
        guard.finish(task.await)
    })
    .catch_unwind()
    .await;
    panic::set_hook(previous);
    match result {
        Ok(exit) => exit,
        // The panic payload can contain the very input that caused it.
        Err(_) => bail!("terminal client panicked"),
    }
}

#[cfg(unix)]
fn stop_signal() -> io::Result<impl Future<Output = ()> + Send> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn stop_signal() -> io::Result<impl Future<Output = ()> + Send> {
    Ok(std::future::pending())
}

/// Armed as soon as raw mode succeeds, including during partial setup.
struct Modes {
    armed: bool,
}

impl Modes {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enabling raw input")?;
        let guard = Self { armed: true };
        if let Err(error) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            Hide,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            return guard.finish(Err(error).context("entering the terminal screen"));
        }
        Ok(guard)
    }

    fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        let restored = restore();
        self.armed = restored.is_err();
        match (result, restored) {
            (result, Ok(())) => result,
            (Ok(_), Err(error)) => Err(error).context("restoring the terminal"),
            (Err(error), Err(cleanup)) => Err(error.context(format!(
                "could not restore the terminal ({cleanup}) after an earlier failure"
            ))),
        }
    }
}

impl Drop for Modes {
    fn drop(&mut self) {
        if self.armed {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "last attempt during unwinding or after reporting a failed restore"
            )]
            let _ = restore();
        }
    }
}

/// Attempt each reversal independently. Even a broken output must not leave
/// the input in raw mode. Report the first failure.
fn restore() -> io::Result<()> {
    let mut out = io::stdout();
    execute!(out, DisableBracketedPaste)
        .and(execute!(out, DisableMouseCapture))
        .and(execute!(out, Show))
        .and(execute!(out, LeaveAlternateScreen))
        .and(disable_raw_mode())
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "rerun this one test on a private PTY in a separate process for the process-wide modes and panic hook"
    )]
    async fn unwind_restores_modes_without_printing_the_panic() {
        const CHILD: &str = "TUI_UNWIND_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let failure = on_screen(async { panic!("private-panic") })
                .await
                .unwrap_err();
            assert_eq!(failure.to_string(), "terminal client panicked");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(verona_testkit::checkout::python())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(CHILD, "1")
            .current_dir(dir.path())
            .args([
                "-B",
                "-c",
                include_str!("../../tests/run/tui/pty.py"),
                r#"{"steps":[],"exit":0,"absent":["private-panic"]}"#,
            ])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tui::terminal::tests::unwind_restores_modes_without_printing_the_panic",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}
