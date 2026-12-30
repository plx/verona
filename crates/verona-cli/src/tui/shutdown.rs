//! Exit and interruption on the terminal's single CLI runtime (#1645).
//!
//! Escape discards a local draft without touching the writer. Ctrl-C while
//! idle exits. While a send awaits acceptance it records a single stop, to
//! be submitted only after a receipt. An accepted turn keeps draining until
//! idle. Active quit asks whether to stay or interrupt and wait. A signal,
//! input failure or draw failure skips the dialog and drains without drawing.
//!
//! Always call `App::shutdown` after the event loop, before restoring terminal
//! modes. The foreground engine belongs exclusively to this host. Its worker
//! returns the writer, then suspend stops child work without sealing sessions.
//! The terminal host reclaims pending setup before this drain (#1646).
//! Never give this host a shared server engine.

use std::{io, panic::AssertUnwindSafe};

use anyhow::{Context, Result, anyhow};
use futures::{FutureExt, Stream, StreamExt};
use tokio::task::JoinError;

use super::{App, Backend, Completion, Event, Exit, Interrupt, Noop, Terminal};

fn worker(job: Result<Result<Completion>, JoinError>) -> Result<Completion> {
    match job {
        Ok(result) => result,
        // A panic payload can contain private input or output.
        Err(error) if error.is_panic() => Err(anyhow!("terminal worker panicked")),
        Err(error) => Err(error).context("joining a terminal worker"),
    }
}

impl App {
    pub(super) fn interrupt_active(&mut self) -> bool {
        self.published = None;
        if let Some(live) = &mut self.live {
            return live.interrupt();
        }
        false
    }

    pub(super) fn defer_quit(&mut self) -> bool {
        self.published = None;
        if let Some(live) = &mut self.live {
            return live.request_quit();
        }
        false
    }

    pub(super) async fn run_loop<B>(
        &mut self,
        screen: &mut Terminal<B>,
        mut events: impl Stream<Item = io::Result<Event>> + Unpin + Send,
        interrupt: &mut Interrupt,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<Exit>
    where
        B: Backend + Send,
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        tokio::pin!(stop);
        let result = AssertUnwindSafe(async {
            loop {
                if self.live.as_ref().is_some_and(super::live::Live::leaving) {
                    return Ok(Exit::Success);
                }
                self.render(screen, &mut Noop)
                    .context("drawing the terminal")?;
                tokio::select! {
                    () = interrupt.pressed() => {
                        if !self.interrupt_active() {
                            return Ok(Exit::Interrupted);
                        }
                    }
                    () = &mut stop => return Ok(Exit::Success),
                    reply = self.host.wait() => {
                        if let Some(opened) = self.host.finish(reply, interrupt).await? {
                            self.start_writer(opened);
                        }
                    }
                    Some(job) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                        self.complete(worker(job)?);
                    }
                    event = events.next() => {
                        let event = event.context("terminal input ended")?.context("reading terminal input")?;
                        if let Some(exit) = self.input(&event) {
                            return Ok(exit);
                        }
                    }
                }
            }
        })
        .catch_unwind()
        .await;
        match result {
            Ok(exit) => exit,
            // Run shutdown on unwind without exposing the panic payload.
            Err(_) => Err(anyhow!("terminal client panicked")),
        }
    }

    pub(super) async fn shutdown(&mut self, mut result: Result<Exit>) -> Result<Exit> {
        self.published = None;
        if let Some(live) = &mut self.live {
            live.interrupt();
        }
        // Finish every owned job. Never schedule a replacement read on exit.
        while let Some(job) = self.jobs.join_next().await {
            match worker(job) {
                Ok(Completion::Live(Some(delivery))) => self.complete_live(*delivery, true),
                Ok(_) => {}
                Err(error) => {
                    result = Err(match result {
                        Ok(_) => error,
                        Err(first) => first.context(error),
                    });
                }
            }
        }
        if let Some(live) = self.live.take() {
            return live.close(result).await;
        }
        result
    }
}
