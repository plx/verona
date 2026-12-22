//! The process's Tokio runtime (#792).
//!
//! verona-cli builds a Tokio runtime only in this module, and a process builds
//! at most one. Each function fixes the flavor a command needs and how its
//! runtime stops, so call sites cannot drift apart.
//!
//! | Function | Flavor | Commands | Shutdown |
//! | --- | --- | --- | --- |
//! | [`run`] | multi-thread | `run`, `sessions resume` | Waits for blocking work |
//! | [`serve`] | multi-thread | `serve` | Kills running helper commands and does not wait |
//! | [`one_shot`] | current-thread | `commands invoke`, `models discover`, `models refresh`, `decision-eval` | Waits for blocking work |
//!
//! Commands that make no asynchronous calls run without a runtime. For
//! example, `verona credentials` uses the blocking OAuth client, which must
//! not run inside one.

use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

use tokio::runtime::{Builder, Runtime};

/// Set when this process builds its runtime.
static BUILT: AtomicBool = AtomicBool::new(false);

/// Runs a session for `verona run` and `verona sessions resume`.
///
/// The session writer, tool processes and provider streams run as tasks
/// beside the command's own future, so the runtime has worker threads.
/// Returning drops the runtime, which waits for blocking work that has already
/// started. That work includes writing a remembered approval rule to a
/// settings file and refreshing an OAuth token, and the process must not exit
/// halfway through either.
///
/// # Errors
///
/// Returns an error if the runtime cannot start or this process already built
/// one.
pub(crate) fn run<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = build(&mut Builder::new_multi_thread())?;
    Ok(runtime.block_on(future))
}

/// Runs `verona serve`, which serves socket clients and session writers
/// concurrently on worker threads.
///
/// Returning shuts the runtime down without waiting for blocking work. Tokio
/// reads standard input on a blocking thread, and that read returns only when
/// the client writes or closes the pipe. After a stop signal the client can
/// keep the pipe open, so waiting could hang the process. The future must
/// therefore settle session writers and connection tasks itself before it
/// returns.
///
/// A credential helper, version check or checkpoint Git may still be running
/// on a blocking thread. That thread enforces its deadline and kills its
/// process group, and it ends with the process, so this kills those commands
/// first.
///
/// # Errors
///
/// Returns an error if the runtime cannot start or this process already built
/// one.
pub(crate) fn serve<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = build(&mut Builder::new_multi_thread())?;
    let output = runtime.block_on(future);
    verona_process::stop_runs();
    runtime.shutdown_background();
    Ok(output)
}

/// Runs a command that makes a bounded set of requests and then exits.
///
/// These commands drive one future and start few tasks, so a single thread
/// is enough. Returning drops the runtime, which waits for blocking work that
/// has already started, as in [`run`].
///
/// # Errors
///
/// Returns an error if the runtime cannot start or this process already built
/// one.
pub(crate) fn one_shot<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = build(&mut Builder::new_current_thread())?;
    Ok(runtime.block_on(future))
}

fn build(builder: &mut Builder) -> io::Result<Runtime> {
    claim(&BUILT)?;
    builder.enable_all().build()
}

/// Records that a runtime exists, or fails if one already did.
fn claim(built: &AtomicBool) -> io::Result<()> {
    if built.swap(true, Ordering::SeqCst) {
        return Err(io::Error::other(
            "this process already built its Tokio runtime",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_claims_one_runtime() {
        let built = AtomicBool::new(false);
        claim(&built).unwrap();
        let second = claim(&built).unwrap_err();
        assert!(second.to_string().contains("already built"), "{second}");
    }
}
