//! Seeded races among actual engine messages, cancellation and late tools (#289).

use super::*;
use async_trait::async_trait;
use proptest::prelude::*;
use std::{cell::RefCell, rc::Rc, time::Duration};
use tokio::sync::watch;
use verona_model::{
    event::{EventKind, RawEvent},
    id::EventId,
    operation::OperationState,
};
use verona_testkit::simulation::{self, JournalCheck, SimResult, SimulationError};
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    result::{ToolError, ToolResult},
};
use verona_types::error::ErrorChain;

struct Probe(watch::Sender<bool>);

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &'static str {
        "probe"
    }
    fn description(&self) -> &'static str {
        "Run the selected simulation probe."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"late":{"type":"boolean"}},"required":["late"]})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        if args["late"] == true {
            self.0.send_replace(true);
            ctx.cancellation().cancelled().await;
            tokio::time::sleep(Duration::from_millis(12)).await;
            return Err(ToolError::failed("injected failure during cleanup"));
        }
        Ok(ToolResult::text("completed before interruption"))
    }
}

#[derive(Default, Debug, PartialEq)]
struct Trace {
    // Compare event identities, causality, kind and virtual tick, independently
    // of temporary filesystem paths or provider transport timing metadata.
    events: Vec<(u64, EventId, EventKind, Vec<EventId>)>,
    ticks: u64,
}

fn reorder_start_before_request(rows: &mut [RawEvent]) {
    if let Some(start) = rows
        .iter()
        .position(|e| e.kind == EventKind::OperationStarted)
        && let Some(request) = rows[..start].iter().position(|e| {
            e.kind == EventKind::OperationRequested
                && rows[start].caused_by.contains(&e.event_ref())
        })
    {
        // A broken writer assigned valid consecutive sequence numbers while
        // committing a start before the request that authorized it.
        let low = rows[request].seq;
        let high = rows[start].seq;
        rows.swap(request, start);
        rows[request].seq = low;
        rows[start].seq = high;
    }
}

#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic; the error is the simulation's own"
)]
fn scenario(seed: u64, plant_bug: bool) -> Result<Trace, SimulationError> {
    let (gate, ready) = watch::channel(false);
    let script = Script::new().turn(
        Turn::new()
            .tool_call("early", "probe", json!({"late":false}))
            .tool_call("late", "probe", json!({"late":true})),
    );
    let mut s = Scenario::start(script, vec![Arc::new(Probe(gate))]);
    s.agent
        .submit(&Item::text(Role::User, "Run both probes."))
        .expect("submit initial message");
    let session = s.agent.session().id();
    let journal = Arc::clone(&s.agent.session().env().journal);
    let message_writer = s.agent.steering();
    let stop = message_writer.clone();
    let completed = Rc::new(RefCell::new(None));
    let writer = Rc::clone(&completed);
    let mut trace = Trace::default();
    let mut check = JournalCheck::default();

    simulation::run(
        seed,
        Duration::from_millis(250),
        |sim| {
            sim.client("writer", async move {
                let output = s.agent.run().await?;
                let states: Vec<_> = output
                    .operations
                    .iter()
                    .map(|id| {
                        s.agent
                            .session()
                            .state()
                            .operations
                            .get(*id)
                            .expect("recorded operation")
                            .state
                    })
                    .collect();
                assert_eq!(output.stop, LoopStop::Interrupted);
                assert_eq!(states, [OperationState::Completed, OperationState::Failed]);
                *writer.borrow_mut() = Some(s.agent.session().state().clone());
                s.model.assert_finished();
                Ok(())
            });
            let mut message_ready = ready.clone();
            sim.client("message", async move {
                message_ready.wait_for(|entered| *entered).await?;
                message_writer
                    .send(Item::text(Role::User, "Keep the observation."), None)
                    .await?;
                Ok(())
            });
            let mut interrupt_ready = ready;
            sim.client("interrupt", async move {
                interrupt_ready.wait_for(|entered| *entered).await?;
                stop.interrupt(None).await?;
                Ok(())
            });
        },
        |step| -> SimResult {
            trace.ticks = step.tick;
            let mut rows = journal.read_events(&session, check.frontier())?;
            if plant_bug {
                reorder_start_before_request(&mut rows);
            }
            for row in rows {
                trace.events.push((
                    step.tick,
                    row.id,
                    row.kind.clone(),
                    row.caused_by.iter().map(|c| c.event_id).collect(),
                ));
                check.observe(row)?;
                if check.state().context.head().is_some() {
                    check.state().context.stack()?;
                }
            }
            Ok(())
        },
    )?;
    let live = completed.take().expect("engine finished");
    assert_eq!(live, *check.state());
    assert_eq!(live.inbox.messages().count(), 2);
    Ok(trace)
}

#[test]
fn different_schedules_exercise_both_command_orders() {
    let mut orders = std::collections::BTreeSet::new();
    for seed in 0..8 {
        let trace = scenario(seed, false).expect("invariants hold");
        let mut relevant = trace
            .events
            .iter()
            .filter_map(|(_, _, kind, _)| match kind {
                EventKind::MessageReceived => Some("message"),
                EventKind::ControlCancellationRequested => Some("interrupt"),
                _ => None,
            });
        assert_eq!(relevant.next(), Some("message")); // The initial user input.
        orders.insert(relevant.collect::<Vec<_>>());
    }
    assert_eq!(
        orders.len(),
        2,
        "both steer-before-interrupt and interrupt-before-steer"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]
    #[test]
    fn generated_seeds_replay_the_real_writer(seed in any::<u64>()) {
        let first = scenario(seed, false).expect("valid first run");
        prop_assert_eq!(first, scenario(seed, false).expect("valid replay"));
    }
}

#[test]
fn replay_engine_seed() {
    let seed = std::env::var("VERONA_SIM_SEED")
        .map_or(Ok(17), |s| s.parse::<u64>())
        .expect("VERONA_SIM_SEED must be an unsigned 64-bit integer");
    let first = scenario(seed, false).expect("valid first run");
    assert_eq!(first, scenario(seed, false).expect("valid replay"));
}

#[test]
fn first_bad_prefix_reports_the_seed_and_tick_of_an_out_of_order_start() {
    let first = scenario(17, true).expect_err("planted journal ordering bug");
    let second = scenario(17, true).expect_err("replay planted bug");
    assert_eq!(
        ErrorChain::new(&first).to_string(),
        ErrorChain::new(&second).to_string()
    );
    assert_eq!(first.seed, 17);
    assert!(first.tick > 0);
    assert!(
        first
            .source
            .to_string()
            .contains("precedes its local cause"),
        "{first}"
    );
}
