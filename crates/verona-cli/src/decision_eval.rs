//! Explicit offline and opt-in live decision experiments (#549).
//!
//! The run reads the wall-clock time from one [`Clock`], which `run` takes
//! from the system. `--stop-unix` is read once, when the arguments are
//! parsed, into the [`Timestamp`] the run compares that clock with.

mod ledger;
mod review;
mod worker;

use std::{
    collections::VecDeque,
    fs::File,
    io::{BufReader, Write},
    path::PathBuf,
    pin::Pin,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use futures::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use verona_decision::{
    eval::{
        Corpus, Split,
        policy::Cutoffs,
        run::{Job, JobId, Plan, Status},
        score::report,
    },
    mode::Threshold,
    subq::{MODEL, SubqTimeout},
};
use verona_types::{
    Blake3Digest,
    time::{Clock, SystemClock, Timestamp},
};

use crate::{
    Exit,
    output::{shown_after, write_json, write_json_pretty},
};
use ledger::Ledger;
use worker::Worker;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// Print the plan digest and job count without reading a key or making calls.
    Freeze,
    /// Use a local scripted backend. No key or network.
    Scripted,
    /// Send the selected pre-action packets to Snap under explicit limits.
    Live,
    /// Read saved responses and regenerate reports without provider access.
    Replay,
    /// Print a blinded private worksheet for human review of a native shadow export.
    Review,
}

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Evaluation mode. Only live can contact a provider.
    #[arg(value_enum)]
    mode: Mode,
    /// Versioned corpus JSON including the split manifest.
    #[arg(long)]
    corpus: PathBuf,
    /// Plan JSON with model, split, policies and optional case selections.
    #[arg(long)]
    plan: PathBuf,
    /// Private append-only JSONL file. Required except for freeze, review or native shadow replay.
    #[arg(long)]
    log: Option<PathBuf>,
    /// Saved observations from inspect approval-shadow. Offline development replay only.
    #[arg(long, conflicts_with = "log")]
    shadow_records: Option<PathBuf>,
    /// Completed private worksheet for offline native shadow replay.
    #[arg(long, requires = "shadow_records")]
    reviews: Option<PathBuf>,
    /// Digest printed by freeze. Required for live runs and held-out scoring.
    #[arg(long)]
    confirm: Option<Blake3Digest>,
    /// Total attempts across the log including retries.
    #[arg(long)]
    max_requests: Option<u64>,
    /// Total token budget, reserving a full Snap window per attempt.
    #[arg(long)]
    max_tokens: Option<u64>,
    /// UTC Unix seconds. Live execution stops at this time.
    #[arg(long, value_parser = unix_seconds())]
    stop_unix: Option<Timestamp>,
    /// Maximum simultaneous requests, from one to sixteen.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=16))]
    concurrency: u16,
    /// Attempts reserved per live request, including the first.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=3))]
    attempts: u32,
    /// Deadline per live batch including backoff.
    #[arg(long, default_value = "15000")]
    timeout_ms: SubqTimeout,
    /// Offline development or calibration sweep, together with --min-confidence.
    #[arg(long, requires = "min_confidence")]
    min_probability: Option<Threshold>,
    /// Offline confidence cutoff, together with --min-probability.
    #[arg(long, requires = "min_probability")]
    min_confidence: Option<Threshold>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    live: bool,
    requests: u64,
    tokens: u64,
    concurrency: u16,
    attempts: u32,
    timeout_ms: SubqTimeout,
    /// When live execution stops. The log's run header keeps it as
    /// `--stop-unix` gave it, in whole seconds since the Unix epoch.
    #[serde(default, with = "unix_secs")]
    stop_unix: Option<Timestamp>,
}

/// Reads `--stop-unix`, whole seconds since the Unix epoch, into the time it
/// names.
fn unix_seconds() -> impl clap::builder::TypedValueParser<Value = Timestamp> {
    use clap::builder::TypedValueParser as _;
    clap::value_parser!(i64)
        .range(0..)
        .map(Timestamp::from_unix_secs)
}

/// An optional time stored as whole seconds since the Unix epoch, as the
/// log's run header keeps `--stop-unix`.
mod unix_secs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use verona_types::time::Timestamp;

    #[expect(
        clippy::ref_option,
        reason = "serde's `with` passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        at: &Option<Timestamp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        at.map(Timestamp::as_unix_secs).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Timestamp>, D::Error> {
        Ok(Option::<i64>::deserialize(deserializer)?.map(Timestamp::from_unix_secs))
    }
}

impl Args {
    /// The exploratory cutoffs, when both flags are given. clap requires
    /// each flag with the other.
    fn sweep(&self) -> Option<Cutoffs> {
        self.min_probability
            .zip(self.min_confidence)
            .map(|(probability, confidence)| Cutoffs {
                probability,
                confidence,
            })
    }

    fn limits(&self, plan: &Plan, clock: &dyn Clock) -> Result<Limits> {
        let live = self.mode == Mode::Live;
        if live {
            ensure!(plan.model.as_str() == MODEL, "live mode requires {MODEL}");
            ensure!(
                self.max_requests.is_some_and(|r| r > 0)
                    && self.max_tokens.is_some_and(|t| t > 0)
                    && self.stop_unix.is_some(),
                "live mode requires positive --max-requests, --max-tokens and an explicit --stop-unix"
            );
        } else {
            ensure!(
                plan.model.as_str() == "scripted-v1" && self.attempts == 1,
                "scripted mode requires scripted-v1 and one attempt"
            );
        }
        if let Some(stop) = self.stop_unix {
            ensure!(
                stop <= clock.now().saturating_add(Duration::from_hours(24)),
                "stop time exceeds a day"
            );
        }
        Ok(Limits {
            live,
            requests: self.max_requests.unwrap_or(u64::MAX),
            tokens: self.max_tokens.unwrap_or(u64::MAX),
            concurrency: self.concurrency,
            attempts: self.attempts,
            timeout_ms: self.timeout_ms,
            stop_unix: self.stop_unix,
        })
    }
}

impl Limits {
    /// Whether live execution must stop at `now`.
    fn expired(self, now: Timestamp) -> bool {
        self.stop_unix.is_some_and(|stop| now >= stop)
    }
}

/// The live part of a run, which waits on jobs and the stop time.
type Drive<'a> = Pin<Box<dyn Future<Output = Result<Exit>> + 'a>>;

pub(crate) fn run(args: &Args, out: &mut impl Write) -> Result<Exit> {
    run_with(args, &SystemClock, out, |drive| {
        crate::runtime::one_shot(drive)?
    })
}

/// Runs `args` against `clock`. `block_on` drives the live part, if the run
/// has one, to completion: `run` passes the process's one runtime, and a test
/// that runs more than once in a process passes a runtime of its own.
fn run_with(
    args: &Args,
    clock: &dyn Clock,
    out: &mut impl Write,
    block_on: impl for<'a> FnOnce(Drive<'a>) -> Result<Exit>,
) -> Result<Exit> {
    let corpus: Corpus = serde_json::from_reader(BufReader::new(File::open(&args.corpus)?))?;
    let plan: Plan = serde_json::from_reader(BufReader::new(File::open(&args.plan)?))?;
    let sweep = args.sweep();
    ensure!(
        sweep.is_none() || (args.mode == Mode::Replay && plan.split != Split::Holdout),
        "threshold sweeps require development or calibration replay"
    );
    if args.mode == Mode::Review {
        ensure!(
            args.log.is_none() && args.shadow_records.is_none() && args.confirm.is_none(),
            "review only needs --corpus and --plan"
        );
        review::native(&corpus, &plan)?;
        plan.jobs(&corpus)?;
        write_json_pretty(out, &review::Worksheet::blank(&corpus)?)?;
        return Ok(Exit::Success);
    }
    if args.shadow_records.is_some() {
        ensure!(
            args.mode == Mode::Replay,
            "shadow records require offline replay"
        );
        review::native(&corpus, &plan)?;
    }
    let corpus = match &args.reviews {
        Some(path) => review::Worksheet::read(path, &corpus)?,
        None => corpus,
    };
    let freeze = plan.freeze(&corpus)?;
    let jobs = plan.jobs(&corpus)?;
    if let Some(path) = &args.shadow_records {
        use std::collections::BTreeMap;
        use verona_decision::eval::{Label, run::Observation};
        ensure!(
            args.confirm.is_none_or(|expected| expected == freeze),
            "shadow freeze mismatch"
        );
        let records: BTreeMap<JobId, Observation<JobId>> =
            serde_json::from_reader(BufReader::new(File::open(path)?))?;
        ensure!(
            jobs.len() == records.len() && jobs.iter().all(|job| records.contains_key(&job.id)),
            "shadow observations do not match the frozen inputs and settings"
        );
        ensure!(
            sweep.is_none()
                || corpus
                    .entries()
                    .any(|(c, _)| matches!(c.label, Label::Human { .. })),
            "adjudicate development cases before exploring shadow thresholds"
        );
        let result = report(&corpus, &plan, &records, args.confirm, sweep)?;
        write_json(out, &result)?;
        return Ok(Exit::Success);
    }
    if args.mode == Mode::Freeze {
        write_json(
            out,
            &serde_json::json!({"freeze":freeze,"experiments":jobs.len(),"model":plan.model,"split":plan.split}),
        )?;
        return Ok(Exit::Success);
    }
    if args.mode == Mode::Live || plan.split == Split::Holdout || args.confirm.is_some() {
        ensure!(
            args.confirm == Some(freeze),
            "run freeze and supply its exact --confirm digest"
        );
    }
    let execute = args.mode != Mode::Replay;
    let limits = execute.then(|| args.limits(&plan, clock)).transpose()?;
    if args.mode == Mode::Live {
        corpus.check_public()?;
    }
    let mut log = Ledger::open(args.log.as_deref().context("missing --log")?, execute)?;
    if plan.split == Split::Holdout {
        log.bind_holdout(&jobs, freeze)?;
    }
    let mut exit = Exit::Success;
    let mut logged = false;
    if let Some(limits) = limits {
        let pending = jobs
            .into_iter()
            .filter(|job| !log.complete(&job.id))
            .collect::<VecDeque<_>>();
        if !pending.is_empty() {
            let worker = Worker::new(limits, &pending, &log, clock)?;
            log.start(&plan, freeze, &limits, clock.now())?;
            logged = true;
            exit = block_on(Box::pin(drive(worker, pending, &mut log, freeze, limits)))?;
        }
    }
    let result = report(&corpus, &plan, &log.records, args.confirm, sweep)?;
    let shown = write_json(out, &result);
    if logged {
        shown_after("saved the results in the log", "the report", shown)?;
    } else {
        shown?;
    }
    Ok(exit)
}

async fn drive(
    worker: Worker<'_>,
    mut queue: VecDeque<Job>,
    log: &mut Ledger,
    freeze: Blake3Digest,
    limits: Limits,
) -> Result<Exit> {
    let clock = worker.clock;
    let cancel = CancellationToken::new();
    let start = Instant::now();
    let mut running = FuturesUnordered::new();
    let mut exit = Exit::Success;
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let timer = async {
        if let Some(stop) = limits.stop_unix {
            tokio::time::sleep(stop.saturating_duration_since(clock.now())).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(timer);
    loop {
        while running.len() < usize::from(limits.concurrency)
            && let Some(job) = queue.pop_front()
        {
            if cancel.is_cancelled() || limits.expired(clock.now()) {
                log.finish(job.empty(Status::Skipped))?;
                continue;
            }
            if !job.policy.questions().is_empty() && !log.fits(&limits) {
                // Wait for a completed reservation to return unused tokens.
                if !running.is_empty() {
                    queue.push_front(job);
                    break;
                }
                log.finish(job.empty(Status::Skipped))?;
                continue;
            }
            log.reserve(
                &job,
                freeze,
                &limits,
                worker.request_hash(&job),
                clock.now(),
            )?;
            running.push(worker.execute(job, start, &cancel, limits));
        }
        if running.is_empty() {
            break;
        }
        tokio::select! {
            biased;
            signal = &mut signal, if !cancel.is_cancelled() => {
                signal?;
                exit = Exit::Interrupted;
                cancel.cancel();
            }
            () = &mut timer, if !cancel.is_cancelled() => cancel.cancel(),
            Some(result) = running.next() => {
                let observation = result?;
                if observation.status == Status::Account {
                    cancel.cancel();
                }
                log.finish(observation)?;
            }
        }
    }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::Parser;
    use serde_json::Value;
    use verona_types::time::ManualClock;

    use super::*;
    use crate::args::{Cli, Command};

    fn parse(extra: &[&str]) -> std::result::Result<Args, clap::Error> {
        let base = [
            "verona",
            "decision-eval",
            "scripted",
            "--corpus",
            "corpus",
            "--plan",
            "plan",
            "--log",
            "run.jsonl",
        ];
        match Cli::try_parse_from(base.iter().chain(extra))?.command {
            Command::DecisionEval(args) => Ok(args),
            other => panic!("expected decision-eval, got {other:?}"),
        }
    }

    #[test]
    fn the_timeout_takes_the_subq_range() -> Result<()> {
        let timeout = |value| parse(&["--timeout-ms", value]);
        assert_eq!(parse(&[])?.timeout_ms.get(), 15_000);
        assert_eq!(timeout("1")?.timeout_ms.get(), 1);
        assert_eq!(timeout("60000")?.timeout_ms.get(), 60_000);
        for value in ["0", "60001", "1.5"] {
            let error = timeout(value).unwrap_err().to_string();
            assert!(
                error.contains("expected a whole number of milliseconds from 1 to 60000"),
                "{value}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn stop_unix_is_read_once_and_logged_as_whole_seconds() -> Result<()> {
        let stop = Timestamp::from_unix_secs(1_797_072_600);
        assert_eq!(parse(&["--stop-unix", "1797072600"])?.stop_unix, Some(stop));
        assert_eq!(parse(&[])?.stop_unix, None);
        for wrong in ["--stop-unix=-1", "--stop-unix=soon", "--stop-unix=1.5"] {
            assert!(parse(&[wrong]).is_err(), "{wrong}");
        }
        let limits = Limits {
            live: false,
            requests: 1,
            tokens: 1,
            concurrency: 1,
            attempts: 1,
            timeout_ms: SubqTimeout::new(1).expect("in range"),
            stop_unix: Some(stop),
        };
        let header = serde_json::to_value(limits)?;
        assert_eq!(header["stop_unix"], 1_797_072_600_i64);
        let read: Limits = serde_json::from_value(header)?;
        assert_eq!(read.stop_unix, Some(stop));
        let none = serde_json::to_value(Limits {
            stop_unix: None,
            ..limits
        })?;
        assert_eq!(none["stop_unix"], Value::Null);
        assert_eq!(serde_json::from_value::<Limits>(none)?.stop_unix, None);
        Ok(())
    }

    /// Drives a run on a runtime of its own. `crate::runtime` builds one
    /// runtime per process, and the test below runs live jobs twice.
    fn block_on(drive: Drive<'_>) -> Result<Exit> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(drive)
    }

    #[test]
    fn a_run_takes_every_time_it_records_or_compares_from_its_clock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("corpus"),
            include_str!("../../verona-testkit/tests/decision-evaluation/seed-v1.json"),
        )?;
        fs::write(
            dir.path().join("plan"),
            include_str!("../../verona-testkit/tests/decision-evaluation/smoke-plan.json"),
        )?;
        let mut args = parse(&["--stop-unix", "1797072600"])?;
        args.corpus = dir.path().join("corpus");
        args.plan = dir.path().join("plan");
        args.log = Some(dir.path().join("run.jsonl"));
        let start = Timestamp::from_millis(1_797_072_356_308);
        let clock = ManualClock::new(start);
        run_with(&args, &clock, &mut Vec::new(), block_on)?;
        let log = fs::read_to_string(dir.path().join("run.jsonl"))?;
        let mut observed = 0;
        for line in log.lines() {
            let event = &serde_json::from_str::<Value>(line)?["event"];
            match event["record"].as_str() {
                Some("run") => {
                    assert_eq!(event["started_ms"], 1_797_072_356_308_i64);
                    assert_eq!(event["limits"]["stop_unix"], 1_797_072_600_i64);
                }
                Some("reserved") => assert_eq!(event["started_ms"], 1_797_072_356_308_i64),
                Some("observed") => {
                    observed += 1;
                    let observation = &event["observation"];
                    assert_eq!(observation["status"], "answered");
                    assert_eq!(observation["started_ms"], 1_797_072_356_308_i64);
                    assert_eq!(observation["ended_ms"], 1_797_072_356_308_i64);
                }
                other => panic!("unexpected record {other:?}"),
            }
        }
        assert_eq!(observed, 18);

        // A stop time more than a day after the clock is refused, and one the
        // clock has reached skips every job.
        args.log = Some(dir.path().join("late.jsonl"));
        args.stop_unix = Some(start.saturating_add(Duration::from_secs(86_401)));
        let error = run_with(&args, &clock, &mut Vec::new(), block_on).unwrap_err();
        assert!(error.to_string().contains("exceeds a day"), "{error}");
        args.stop_unix = Some(start);
        let mut out = Vec::new();
        run_with(&args, &clock, &mut out, block_on)?;
        let report: Value = serde_json::from_slice(&out)?;
        let cases = report["cases"].as_array().expect("cases");
        assert_eq!(cases.len(), 18);
        assert!(cases.iter().all(|case| case["status"] == "skipped"));
        Ok(())
    }
}
