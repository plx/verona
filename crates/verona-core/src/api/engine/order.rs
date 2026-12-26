//! The order in which a session applies its clients' commands (#1287).
//!
//! A command takes a [`Place`] in the session's [`Line`] as it is submitted,
//! before any of its work starts, and keeps it until it is applied or
//! rejected. How long it waits there depends on what it does:
//!
//! - A message, a local command or a control waits until every command before
//!   it has given up its place.
//! - An answer never waits. The turn that asked waits for it, and a command
//!   in front can be waiting for that turn.
//! - An interrupt does not wait while a turn runs, for the same reason. While
//!   no turn runs, no command waits for one to end, so the interrupt waits
//!   like a message and can stop the turn that a command in front starts.
//!
//! So no wait forms a circle. A command waits only for commands in front of it
//! and for the running turn. The turn waits for clients only when it needs an
//! answer or an interrupt, and those pass.

use std::{collections::BTreeSet, sync::Arc};

use tokio::sync::watch;

/// The places of the commands that a session has received and not finished.
#[derive(Debug, Default)]
pub(super) struct Line(watch::Sender<Places>);

#[derive(Debug, Default)]
struct Places {
    next: u64,
    taken: BTreeSet<u64>,
}

impl Line {
    /// Takes the place behind every command that has one.
    pub(super) fn join(self: &Arc<Self>) -> Place {
        let mut number = 0;
        self.0.send_modify(|places| {
            number = places.next;
            places.next += 1;
            places.taken.insert(number);
        });
        Place {
            line: Arc::clone(self),
            number,
        }
    }
}

/// One command's place. Dropping it lets the commands behind it go on, also
/// when the command fails, panics or is cancelled.
#[derive(Debug)]
pub(super) struct Place {
    line: Arc<Line>,
    number: u64,
}

impl Place {
    /// Waits until no command in front has its place any more.
    pub(super) async fn wait(&self) {
        let mut places = self.line.0.subscribe();
        #[expect(
            clippy::let_underscore_must_use,
            reason = "this only fails once the sender is dropped, and `line` keeps it"
        )]
        let _ = places
            .wait_for(|places| places.taken.first() == Some(&self.number))
            .await;
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.line.0.send_modify(|places| {
            places.taken.remove(&self.number);
        });
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;

    use super::*;

    #[test]
    fn a_place_is_first_once_every_place_before_it_is_given_up() {
        let line = Arc::new(Line::default());
        let [first, second, third] = std::array::from_fn(|_| line.join());
        assert!(first.wait().now_or_never().is_some());
        // An answer can finish before the commands in front of it.
        drop(second);
        assert!(third.wait().now_or_never().is_none());
        let fourth = line.join();
        drop(first);
        assert!(third.wait().now_or_never().is_some());
        assert!(fourth.wait().now_or_never().is_none());
        drop(third);
        assert!(fourth.wait().now_or_never().is_some());
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the command and checks its panic"
    )]
    async fn a_command_that_panics_gives_up_its_place() {
        let line = Arc::new(Line::default());
        let (first, second) = (line.join(), line.join());
        let command = tokio::spawn(async move {
            let _place = first;
            // Unwind without the panic hook, which would print to stderr.
            std::panic::resume_unwind(Box::new("the command failed"));
        });
        second.wait().await;
        assert!(command.await.expect_err("the command panics").is_panic());
    }
}
