//! Tear's scheduler picks ready actor futures, no nested simulation (#525).

use super::*;
use futures::task::{ArcWake, waker};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    task::Context,
};
use tear_host::{
    Choice, Failure, Host, HostCtx, Hosts, StepScheduler, Task, Test, TestInfo, World, g,
};

struct Ready(AtomicBool);

impl ArcWake for Ready {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.0.store(true, Ordering::SeqCst);
    }
}

struct Job {
    task: Task,
    future: Pin<Box<dyn Future<Output = SimResult>>>,
    awake: Arc<Ready>,
}

async fn drive(
    scheduler: &Mutex<StepScheduler>,
    actors: Vec<Actor>,
    trial: &mut Trial,
) -> SimResult {
    let mut jobs: Vec<_> = actors
        .into_iter()
        .enumerate()
        .map(|(i, (name, future))| Job {
            task: Task::new(i.to_string()).labeled(name),
            future,
            awake: Arc::new(Ready(AtomicBool::new(true))),
        })
        .collect();
    let start = tokio::time::Instant::now();
    for _ in 0..1024 {
        if start.elapsed() > LIMIT {
            return Err("Tear virtual time exhausted".into());
        }
        let runnable: Vec<_> = jobs
            .iter()
            .filter(|j| j.awake.0.load(Ordering::SeqCst))
            .map(|j| j.task.clone())
            .collect();
        if runnable.is_empty() {
            // No actor can make progress. Give Tokio's paused timer driver a turn.
            tokio::time::sleep(Duration::from_millis(1)).await;
            continue;
        }
        let choice = scheduler.lock().expect("scheduler").pick(&runnable);
        let pos = jobs
            .iter()
            .position(|j| j.task == runnable[choice])
            .expect("live task");
        let job = &mut jobs[pos];
        job.awake.0.store(false, Ordering::SeqCst);
        let wake = waker(job.awake.clone());
        let progress = job.future.as_mut().poll(&mut Context::from_waker(&wake));
        trial.observe(u64::try_from(start.elapsed().as_millis())?)?;
        if let std::task::Poll::Ready(result) = progress {
            result?;
            jobs.remove(pos);
        }
        if jobs.is_empty() {
            return Ok(());
        }
    }
    Err("Tear poll bound exhausted".into())
}

#[derive(Default)]
struct App {
    scheduler: Mutex<StepScheduler>,
    report: Option<Observation>,
}

struct Engine;

impl Host for Engine {
    type App = App;
    type Action = Plan;
    type Reply = ();
    type Snap = Value;

    fn open(&self, _: &HostCtx) -> Result<App, Failure> {
        Ok(App::default())
    }

    fn scheduler<'a>(&'a self, app: &'a App) -> Option<&'a Mutex<StepScheduler>> {
        Some(&app.scheduler)
    }

    fn act(&self, app: &mut App, plan: Plan, ctx: &HostCtx) -> Result<(), Failure> {
        let start = Instant::now();
        let (mut trial, actors) = Trial::new(plan, ctx.bug.as_deref() == Some("reorder"));
        let run = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("virtual clock")
            .block_on(drive(&app.scheduler, actors, &mut trial))
            .and_then(|()| trial.finish());
        let report = trial.report(ctx.seed, run);
        let scheduler = app.scheduler.lock().expect("scheduler");
        record(
            &report,
            &json!({"log":scheduler.log(),"unmatched":scheduler.unmatched()}),
            start.elapsed(),
        );
        app.report = Some(report);
        Ok(())
    }

    fn observe(&self, app: &App, _: &HostCtx) -> Option<Value> {
        app.report.as_ref().map(|r| json!(r))
    }
}

struct Comparison {
    id: &'static str,
    generated: bool,
}

impl Test for Comparison {
    type State = ();
    type Action = Plan;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: self.id.into(),
            description: Some("Verona writer, steering, interruption and tool cleanup".into()),
            max_steps: Some(1),
            bug: Some("reorder".into()),
            services: None,
            hosts: vec!["app".into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("app", Engine)
    }

    fn state(&self) {}

    fn choices(&self, w: &World<'_, ()>) -> Vec<Choice<Plan>> {
        if w.app::<App>("app").report.is_some() {
            vec![]
        } else if self.generated {
            vec![Choice::generated(
                "race",
                g::object([
                    ("messages", g::int(1, 3)),
                    ("interrupts", g::int(1, 3)),
                    ("defer_repeats", g::boolean()),
                    ("delay_ms", g::element([6, 12, 24])),
                    ("succeed", g::boolean()),
                ]),
            )]
        } else {
            vec![Choice::exact(Plan::BASELINE)]
        }
    }

    fn act(&self, w: &mut World<'_, ()>, action: Plan) -> Result<(), Failure> {
        w.send("app", action);
        Ok(())
    }

    fn check(&self, w: &World<'_, ()>) -> Result<(), Failure> {
        if let Some(report) = &w.app::<App>("app").report
            && let Some(id) = report.identity
        {
            return Err(Failure::assert(
                id,
                report.reason.as_deref().expect("symptom"),
            ));
        }
        Ok(())
    }
}

pub(super) fn serve() {
    tear_host::serve_tests(vec![
        Box::new(Comparison {
            id: "baseline",
            generated: false,
        }),
        Box::new(Comparison {
            id: "extension",
            generated: true,
        }),
    ])
    .expect("serve Tear trial");
}
