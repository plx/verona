//! Explicit offline and opt-in live decision experiments (#549).

mod ledger;
mod review;
mod worker;

use std::{
    collections::VecDeque,
    fs::File,
    io::{BufReader, Write},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use futures::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use verona_decision::{
    eval::{
        Corpus, Split,
        run::{Job, Plan, Status},
        score::report,
    },
    subq::{MODEL, SubqTimeout},
};
use verona_provider::adapter::CancelToken;

use crate::Exit;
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
    confirm: Option<String>,
    /// Total attempts across the log including retries.
    #[arg(long)]
    max_requests: Option<u64>,
    /// Total token budget, reserving a full Snap window per attempt.
    #[arg(long)]
    max_tokens: Option<u64>,
    /// UTC Unix seconds. Live execution stops at this time.
    #[arg(long)]
    stop_unix: Option<u64>,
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
    min_probability: Option<f64>,
    /// Offline confidence cutoff, together with --min-probability.
    #[arg(long, requires = "min_probability")]
    min_confidence: Option<f64>,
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
    stop_unix: Option<u64>,
}

impl Args {
    fn limits(&self, plan: &Plan) -> Result<Limits> {
        let live = self.mode == Mode::Live;
        if live {
            ensure!(plan.model == MODEL, "live mode requires {MODEL}");
            ensure!(
                self.max_requests.is_some_and(|r| r > 0)
                    && self.max_tokens.is_some_and(|t| t > 0)
                    && self.stop_unix.is_some(),
                "live mode requires positive --max-requests, --max-tokens and an explicit --stop-unix"
            );
        } else {
            ensure!(
                plan.model == "scripted-v1" && self.attempts == 1,
                "scripted mode requires scripted-v1 and one attempt"
            );
        }
        if let Some(stop) = self.stop_unix {
            ensure!(stop <= now() / 1000 + 86_400, "stop time exceeds a day");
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

#[expect(
    clippy::disallowed_methods,
    reason = "#762 replaces this milliseconds helper with the injected clock"
)]
fn now() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

impl Limits {
    fn expired(self) -> bool {
        self.stop_unix.is_some_and(|stop| now() / 1000 >= stop)
    }
}

pub(crate) fn run(args: &Args, out: &mut impl Write) -> Result<Exit> {
    let corpus: Corpus = serde_json::from_reader(BufReader::new(File::open(&args.corpus)?))?;
    let plan: Plan = serde_json::from_reader(BufReader::new(File::open(&args.plan)?))?;
    let sweep = args.min_probability.zip(args.min_confidence);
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
        serde_json::to_writer_pretty(&mut *out, &review::Worksheet::blank(&corpus)?)?;
        writeln!(out)?;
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
            args.confirm
                .as_ref()
                .is_none_or(|expected| *expected == freeze),
            "shadow freeze mismatch"
        );
        let records: BTreeMap<String, Observation> =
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
        let result = report(&corpus, &plan, &records, args.confirm.as_deref(), sweep)?;
        serde_json::to_writer(&mut *out, &result)?;
        writeln!(out)?;
        return Ok(Exit::Success);
    }
    if args.mode == Mode::Freeze {
        writeln!(
            out,
            "{}",
            serde_json::json!({"freeze":freeze,"experiments":jobs.len(),"model":plan.model,"split":plan.split})
        )?;
        return Ok(Exit::Success);
    }
    if args.mode == Mode::Live || plan.split == Split::Holdout || args.confirm.is_some() {
        ensure!(
            args.confirm.as_ref() == Some(&freeze),
            "run freeze and supply its exact --confirm digest"
        );
    }
    let execute = args.mode != Mode::Replay;
    let limits = execute.then(|| args.limits(&plan)).transpose()?;
    if args.mode == Mode::Live {
        corpus.check_public()?;
    }
    let mut log = Ledger::open(args.log.as_deref().context("missing --log")?, execute)?;
    if plan.split == Split::Holdout {
        log.bind_holdout(&jobs, &freeze)?;
    }
    let mut exit = Exit::Success;
    if let Some(limits) = limits {
        let pending = jobs
            .into_iter()
            .filter(|job| !log.complete(&job.id))
            .collect::<VecDeque<_>>();
        if !pending.is_empty() {
            let worker = Worker::new(limits, &pending, &log)?;
            log.start(&plan, &freeze, &limits)?;
            exit = crate::runtime::one_shot(drive(worker, pending, &mut log, &freeze, limits))??;
        }
    }
    let result = report(&corpus, &plan, &log.records, args.confirm.as_deref(), sweep)?;
    serde_json::to_writer(&mut *out, &result)?;
    writeln!(out)?;
    Ok(exit)
}

#[expect(
    clippy::disallowed_methods,
    reason = "#762 decides: the run's start, against which each job is timed"
)]
async fn drive(
    worker: Worker,
    mut queue: VecDeque<Job>,
    log: &mut Ledger,
    freeze: &str,
    limits: Limits,
) -> Result<Exit> {
    let cancel = CancelToken::new();
    let start = Instant::now();
    let mut running = FuturesUnordered::new();
    let mut exit = Exit::Success;
    let signal = tokio::signal::ctrl_c();
    tokio::pin!(signal);
    let timer = async {
        if let Some(stop) = limits.stop_unix {
            tokio::time::sleep(Duration::from_millis((stop * 1000).saturating_sub(now()))).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(timer);
    loop {
        while running.len() < usize::from(limits.concurrency)
            && let Some(job) = queue.pop_front()
        {
            if cancel.is_cancelled() || limits.expired() {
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
            log.reserve(&job, freeze, &limits, worker.request_hash(&job))?;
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
    use clap::Parser;

    use crate::args::{Cli, Command};

    fn timeout(value: Option<&str>) -> Result<u64, String> {
        let mut command_line = vec![
            "verona",
            "decision-eval",
            "freeze",
            "--corpus",
            "corpus.json",
            "--plan",
            "plan.json",
        ];
        command_line.extend(value.iter().flat_map(|value| ["--timeout-ms", value]));
        match Cli::try_parse_from(command_line)
            .map_err(|error| error.to_string())?
            .command
        {
            Command::DecisionEval(args) => Ok(args.timeout_ms.get()),
            command => panic!("parsed {command:?}"),
        }
    }

    #[test]
    fn the_timeout_takes_the_subq_range() {
        assert_eq!(timeout(None), Ok(15_000));
        assert_eq!(timeout(Some("1")), Ok(1));
        assert_eq!(timeout(Some("60000")), Ok(60_000));
        for value in ["0", "60001", "1.5"] {
            let error = timeout(Some(value)).unwrap_err();
            assert!(
                error.contains("expected a whole number of milliseconds from 1 to 60000"),
                "{value}: {error}"
            );
        }
    }
}
