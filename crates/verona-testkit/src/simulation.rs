//! Deterministic engine interleavings and journal-prefix checks (#289).
//!
//! Register cooperating tasks on separate simulated hosts so the seed chooses
//! their polling order. Use simulated timers, explicit message ordering and
//! fixture IDs and clocks for reproducible behavior. The check runs after each
//! tick, including the last. Read each new journal event in order so transient
//! violations inside a tick remain visible.
//!
//! ```
//! use std::time::Duration;
//! use verona_testkit::simulation::run;
//!
//! let last = run(17, Duration::from_millis(50), |sim| {
//!     sim.client("sender", async {
//!         tokio::time::sleep(Duration::from_millis(4)).await;
//!         Ok(())
//!     });
//! }, |step| {
//!     assert!(step.tick > 0);
//!     Ok(())
//! })?;
//! assert!(last.elapsed >= Duration::from_millis(4));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use verona_model::{
    apply::AnyEvent,
    event::RawEvent,
    id::{EventId, Seq},
    state::SessionState,
};

/// The simulated host and network API for registering scenario actors.
pub use turmoil::{Result as SimResult, Sim, net};
use verona_types::error::ErrorChain;

/// The simulation frontier immediately after a scheduler tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// The seed supplied to the scheduler.
    pub seed: u64,
    /// One-based tick number.
    pub tick: u64,
    /// Elapsed virtual time.
    pub elapsed: Duration,
}

/// A host failure, timeout or failed invariant at a reproducible frontier.
#[derive(Debug, thiserror::Error)]
#[error("simulation seed {seed} failed at tick {tick} ({elapsed:?})")]
pub struct SimulationError {
    /// The seed that replays the failing schedule.
    pub seed: u64,
    /// The first failing tick.
    pub tick: u64,
    /// Elapsed simulation time at the failure.
    pub elapsed: Duration,
    /// The reported host, timeout or invariant error.
    #[source]
    pub source: Box<dyn std::error::Error>,
}

/// Runs the registered actors until all clients finish, checking each
/// one-millisecond tick. The seed controls host order and simulated link timing.
/// Errors returned by the checker include the seed and the first failing tick.
///
/// # Errors
///
/// Returns the failing tick if a client fails, the simulated duration expires,
/// or the checker rejects the observed state.
pub fn run(
    seed: u64,
    limit: Duration,
    register: impl FnOnce(&mut Sim<'_>),
    mut check: impl FnMut(Step) -> SimResult,
) -> Result<Step, SimulationError> {
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(SystemTime::UNIX_EPOCH)
        .tick_duration(Duration::from_millis(1))
        .simulation_duration(limit)
        .enable_random_order()
        .build();
    register(&mut sim);
    let mut tick = 0;
    loop {
        tick += 1;
        let outcome = sim.step();
        let step = Step {
            seed,
            tick,
            elapsed: sim.elapsed(),
        };
        let at = |source| SimulationError {
            seed,
            tick,
            elapsed: step.elapsed,
            source,
        };
        check(step).map_err(at)?;
        if outcome.map_err(at)? {
            return Ok(step);
        }
    }
}

/// Incrementally checks one session's durable history in a simulation.
/// Every event must occupy the next sequence number, have a unique ID, name
/// only preceding local causes and apply to the model's current state.
/// A scenario that spans sessions can check foreign causes against the source journal.
#[derive(Debug, Default)]
pub struct JournalCheck {
    seen: BTreeSet<EventId>,
    state: SessionState,
}

impl JournalCheck {
    /// The last verified sequence, or zero before the first event.
    #[must_use]
    pub fn frontier(&self) -> Seq {
        self.state.applied_through_seq.unwrap_or(Seq::ZERO)
    }

    /// The replayed state at the current frontier.
    #[must_use]
    pub const fn state(&self) -> &SessionState {
        &self.state
    }

    /// Checks the next journal event and advances the verified prefix.
    ///
    /// # Errors
    ///
    /// Returns the offending event and reason when sequence, identity,
    /// causality, schema or the model reducer rejects the next event.
    pub fn observe(&mut self, row: RawEvent) -> SimResult {
        let id = row.id;
        let seq = row.seq;
        if self.frontier().next() != Some(seq) {
            return Err(
                format!("event {id} at {seq} is not next after {}", self.frontier()).into(),
            );
        }
        if self.seen.contains(&id) {
            return Err(format!("duplicate event {id} at {seq}").into());
        }
        if let Some(cause) = row
            .caused_by
            .iter()
            .find(|c| c.session_id == row.session_id && !self.seen.contains(&c.event_id))
        {
            return Err(format!(
                "event {id} at {seq} precedes its local cause {}",
                cause.event_id
            )
            .into());
        }
        let event = AnyEvent::from_raw(row)
            .map_err(|e| format!("event {id} at {seq}: {}", ErrorChain::new(&e)))?;
        self.state
            .apply(&event)
            .map_err(|e| format!("event {id} at {seq}: {e}"))?;
        self.seen.insert(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checker_observes_every_tick_and_returned_failures_keep_the_frontier() {
        let mut observed = Vec::new();
        let error = run(
            9,
            Duration::from_millis(20),
            |sim| sim.client("worker", std::future::pending()),
            |step| {
                observed.push(step);
                if step.tick == 3 {
                    return Err("injected invariant failure".into());
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(
            observed.iter().map(|s| s.tick).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            (error.seed, error.tick, error.elapsed),
            (9, 3, Duration::from_millis(3))
        );
        assert_eq!(error.source.to_string(), "injected invariant failure");
    }

    #[test]
    fn stalled_clients_exhaust_virtual_time() {
        let error = run(
            13,
            Duration::from_millis(2),
            |sim| sim.client("stalled", std::future::pending()),
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.seed, 13);
        assert!(error.elapsed > Duration::from_millis(2));
        assert!(error.source.to_string().contains("without completing"));
    }
}
