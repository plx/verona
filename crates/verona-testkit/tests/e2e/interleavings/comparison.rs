//! Disposable #525 comparison. Same futures, SQLite, tools and oracle on both paths.

use super::*;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Instant;
use verona_model::{
    id::{MessageId, OperationId, RevisionId},
    state::SessionState,
};
use verona_store::objects::Digest;

mod tear;
mod turmoil;

const INITIAL: &str = "Run both probes.";
const LIMIT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Plan {
    messages: u8,
    interrupts: u8,
    defer_repeats: bool,
    delay_ms: u64,
    succeed: bool,
}

impl Plan {
    const BASELINE: Self = Self {
        messages: 1,
        interrupts: 1,
        defer_repeats: false,
        delay_ms: 12,
        succeed: false,
    };
}

fn correction(index: u8) -> Item {
    let text = if index == 0 {
        "Keep the observation.".to_owned()
    } else {
        format!("Also remember correction {index}.")
    };
    Item::text(Role::User, text)
}

#[derive(Debug, Default, Serialize)]
struct History {
    edges: Vec<String>,
    elapsed_ms: u64,
    receipts: Vec<(u8, MessageId)>,
    cancellations: Vec<EventId>,
    rejected: Vec<String>,
}

type Log = Arc<Mutex<History>>;

fn mark(log: &Log, edge: impl Into<String>) {
    log.lock().expect("history").edges.push(edge.into());
}

struct BoundaryProbe {
    ready: watch::Sender<u8>,
    plan: Plan,
    log: Log,
}

#[async_trait]
impl Tool for BoundaryProbe {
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
        if args["late"] == false {
            mark(&self.log, "early-result");
            return Ok(ToolResult::text("completed before interruption"));
        }
        mark(&self.log, "late-entered");
        self.ready.send_replace(1);
        ctx.cancellation().cancelled().await;
        let start = tokio::time::Instant::now();
        mark(&self.log, "cleanup-began");
        self.ready.send_replace(2);
        tokio::time::sleep(Duration::from_millis(self.plan.delay_ms)).await;
        self.log.lock().expect("history").elapsed_ms =
            u64::try_from(start.elapsed().as_millis()).expect("short simulation");
        mark(&self.log, "cleanup-ended");
        if self.plan.succeed {
            Ok(ToolResult::text("success despite cancellation"))
        } else {
            Err(ToolError::failed("injected failure during cleanup"))
        }
    }
}

type Actor = (&'static str, Pin<Box<dyn Future<Output = SimResult>>>);

struct Live {
    files: Workspace,
    state: SessionState,
    stop: LoopStop,
    operations: Vec<OperationId>,
}

struct Trial {
    plan: Plan,
    order_fault: bool,
    env: SessionEnv,
    session: SessionId,
    initial: MessageId,
    live: Rc<RefCell<Option<Live>>>,
    log: Log,
    checker: JournalCheck,
    events: Vec<(u64, EventId, EventKind, Vec<EventId>)>,
    boundary: u64,
    failed_prefix: Option<String>,
    states: Vec<OperationState>,
    replay_equal: bool,
    running_head: Option<RevisionId>,
    same_head_updates: usize,
}

impl Trial {
    fn new(plan: Plan, order_fault: bool) -> (Self, Vec<Actor>) {
        let (gate, ready) = watch::channel(0);
        let log = Log::default();
        let script = Script::new().turn(
            Turn::new()
                .tool_call("early", "probe", json!({"late": false}))
                .tool_call("late", "probe", json!({"late": true})),
        );
        let mut s = Scenario::start(
            script,
            vec![Arc::new(BoundaryProbe {
                ready: gate,
                plan,
                log: log.clone(),
            })],
        );
        let initial = s
            .agent
            .submit(&Item::text(Role::User, INITIAL))
            .expect("submit");
        let trial = Self {
            plan,
            order_fault,
            initial,
            session: s.agent.session().id(),
            env: s.agent.session().env().clone(),
            live: Rc::default(),
            log: log.clone(),
            checker: JournalCheck::default(),
            events: vec![],
            boundary: 0,
            failed_prefix: None,
            states: vec![],
            replay_equal: false,
            running_head: None,
            same_head_updates: 0,
        };
        let sender = s.agent.steering();
        let completed = trial.live.clone();
        let writer: Actor = (
            "writer",
            Box::pin(async move {
                let outcome = s.agent.run().await?;
                s.model.assert_finished();
                mark(&log, "writer-returned");
                *completed.borrow_mut() = Some(Live {
                    files: s.files,
                    state: s.agent.session().state().clone(),
                    stop: outcome.stop,
                    operations: outcome.operations,
                });
                Ok(())
            }),
        );
        let mut actors = vec![writer];
        for i in 0..plan.messages {
            let mut gate = ready.clone();
            let log = trial.log.clone();
            let sender = sender.clone();
            actors.push((
                ["message", "message2", "message3"][usize::from(i)],
                Box::pin(async move {
                    gate.wait_for(|p| *p >= phase(plan, i)).await?;
                    mark(&log, format!("send-{i}"));
                    let result = sender.send(correction(i), None).await;
                    let mut history = log.lock().expect("history");
                    match result {
                        Ok(id) => history.receipts.push((i, id)),
                        Err(e) => history.rejected.push(format!("send-{i}: {e}")),
                    }
                    history.edges.push(format!("reply-message-{i}"));
                    Ok(())
                }),
            ));
        }
        for i in 0..plan.interrupts {
            let mut gate = ready.clone();
            let log = trial.log.clone();
            let sender = sender.clone();
            actors.push((
                ["interrupt", "interrupt2", "interrupt3"][usize::from(i)],
                Box::pin(async move {
                    gate.wait_for(|p| *p >= phase(plan, i)).await?;
                    mark(&log, format!("stop-{i}"));
                    let result = sender.interrupt(None).await;
                    let mut history = log.lock().expect("history");
                    match result {
                        Ok(id) => history.cancellations.push(id.event_id),
                        Err(e) => history.rejected.push(format!("stop-{i}: {e}")),
                    }
                    history.edges.push(format!("reply-interrupt-{i}"));
                    Ok(())
                }),
            ));
        }
        (trial, actors)
    }

    // The same incremental oracle runs inside a Tear step and after each Turmoil tick.
    fn observe(&mut self, tick: u64) -> SimResult {
        self.boundary = tick;
        let mut rows = self
            .env
            .journal
            .read_events(&self.session, self.checker.frontier())?;
        if self.order_fault {
            reorder_start_before_request(&mut rows);
        }
        for row in rows {
            let head = self.checker.state().head_revision_id;
            let steering = self.running_head.is_some()
                && matches!(
                    row.kind,
                    EventKind::MessageReceived | EventKind::ControlCancellationRequested
                );
            if row.kind == EventKind::OperationStarted {
                self.running_head = head;
            }
            if matches!(
                row.kind,
                EventKind::OperationCompleted | EventKind::OperationFailed
            ) {
                let id: OperationId = serde_json::from_value(row.data["operation_id"].clone())?;
                let op = self
                    .checker
                    .state()
                    .operations
                    .get(id)
                    .ok_or("unknown result")?;
                if op.state != OperationState::CancellationRequested {
                    return Err("settlement without a prior cancellation request".into());
                }
            }
            self.events.push((
                tick,
                row.id,
                row.kind.clone(),
                row.caused_by.iter().map(|c| c.event_id).collect(),
            ));
            if let Err(e) = self.checker.observe(row) {
                self.failed_prefix = Some(e.to_string());
                return Err(e);
            }
            if steering {
                if head != self.running_head || head != self.checker.state().head_revision_id {
                    return Err("steering advanced the running operation's head".into());
                }
                self.same_head_updates += 1;
            }
            if self.checker.state().context.head().is_some() {
                self.checker.state().context.stack()?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> SimResult {
        let live = self.live.take().ok_or("missing writer")?;
        let reopened = Session::open(storage(&live.files.0), self.session)?;
        if *self.checker.state() != live.state || *reopened.state() != live.state {
            return Err("live/reducer/reopened disagreement".into());
        }
        self.replay_equal = true;
        if live.stop != LoopStop::Interrupted || live.operations.len() != 2 {
            return Err("expected interrupted run with two operations".into());
        }
        let mut calls = live.state.invocations.records();
        let invocation = calls.next().ok_or("no invocation")?.input.invocation_id;
        if calls.next().is_some() {
            return Err("late receipt started an extra invocation".into());
        }
        for id in live.operations {
            let op = live.state.operations.get(id).ok_or("missing operation")?;
            self.states.push(op.state);
            if op.origin_invocation_id != Some(invocation) || op.result_ref.is_none() {
                return Err("result detached from its origin".into());
            }
        }
        let late = if self.plan.succeed {
            OperationState::Completed
        } else {
            OperationState::Failed
        };
        if self.states != [OperationState::Completed, late] {
            return Err("cancellation changed an actual outcome".into());
        }
        self.validate_commands(&live.state, invocation)
    }

    fn validate_commands(
        &self,
        state: &SessionState,
        invocation: verona_model::id::InvocationId,
    ) -> SimResult {
        let log = self.log.lock().expect("history");
        let position = |name: &str| {
            log.edges
                .iter()
                .position(|s| s == name)
                .ok_or("missing edge")
        };
        let begin = position("late-entered")?;
        let cancel = position("cleanup-began")?;
        let finish = position("cleanup-ended")?;
        if !(position("early-result")? < begin
            && begin < cancel
            && cancel < finish
            && finish < position("writer-returned")?
            && log.elapsed_ms >= self.plan.delay_ms)
        {
            return Err("cleanup missing or short".into());
        }
        for (action, count) in [("send", self.plan.messages), ("stop", self.plan.interrupts)] {
            for i in 0..count {
                let t = position(&format!("{action}-{i}"))?;
                let start = if phase(self.plan, i) == 2 {
                    cancel
                } else {
                    begin
                };
                if t <= start || t >= finish {
                    return Err("command did not overlap late call".into());
                }
            }
        }
        if !log.rejected.is_empty() {
            return Err(
                format!("input rejected before cleanup finished: {:?}", log.rejected).into(),
            );
        }
        let rows = self
            .events
            .iter()
            .filter(|r| r.2 == EventKind::ControlCancellationRequested);
        let committed: std::collections::BTreeSet<_> = rows.map(|r| r.1).collect();
        if committed.len() != usize::from(self.plan.interrupts)
            || committed != log.cancellations.iter().copied().collect()
        {
            return Err("interrupt acknowledgement mismatch".into());
        }
        if state.inbox.messages().count() != 1 + usize::from(self.plan.messages)
            || log.receipts.len() != usize::from(self.plan.messages)
            || self.same_head_updates != usize::from(self.plan.messages + self.plan.interrupts)
        {
            return Err("inbox count disagreement".into());
        }
        let original = state
            .inbox
            .get(self.initial)
            .ok_or("initial receipt missing")?;
        if original.presented_in != [invocation] {
            return Err("initial input unpresented".into());
        }
        for (index, id) in &log.receipts {
            let m = state.inbox.get(*id).ok_or("acknowledged receipt missing")?;
            let object = self
                .env
                .store
                .get(&Digest::from_bytes(*m.received.content_ref.digest()))?;
            if serde_json::from_slice::<Item>(&object.bytes)? != correction(*index)
                || !m.presented_in.is_empty()
                || !m.is_pending()
            {
                return Err("lost or retroactively presented correction".into());
            }
        }
        Ok(())
    }
}

fn phase(plan: Plan, index: u8) -> u8 {
    if index > 0 && plan.defer_repeats {
        2
    } else {
        1
    }
}

#[derive(Debug, Serialize)]
struct Observation {
    seed: u64,
    plan: Plan,
    identity: Option<&'static str>,
    reason: Option<String>,
    trace: Value,
}

impl Trial {
    fn report(&self, seed: u64, run: SimResult) -> Observation {
        let reason = run.err().map(|e| e.to_string());
        let identity = reason.as_ref().map(|message| {
            if self.failed_prefix.is_some() && message.contains("precedes its local cause") {
                "start-before-cause"
            } else if message.starts_with("input rejected before cleanup finished:") {
                "input-lost-during-cleanup"
            } else {
                "harness-or-invariant"
            }
        });
        Observation {
            seed,
            plan: self.plan,
            identity,
            reason,
            trace: json!({
                "events": self.events,
                "boundary_ms": self.boundary,
                "verified": self.checker.frontier(),
                "history": *self.log.lock().expect("history"),
                "states": self.states,
                "replay_equal": self.replay_equal,
                "same_head_updates": self.same_head_updates,
            }),
        }
    }
}

fn record(obs: &Observation, scheduler: &Value, elapsed: Duration) {
    let path = std::env::var_os("VERONA_525_OUTPUT").expect("evidence file");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("write evidence");
    let evidence =
        json!({"observation": obs, "scheduling": scheduler, "runtime_us": elapsed.as_micros()});
    writeln!(file, "{evidence}").expect("write observation");
}

#[test]
#[ignore = "disposable #525 runner, see comparison/525/README.md"]
fn run_trial() {
    if let Some(request) = std::env::var_os("VERONA_525_TURMOIL") {
        turmoil::batch(&std::fs::read(request).expect("read request"));
    } else {
        tear::serve();
    }
}
