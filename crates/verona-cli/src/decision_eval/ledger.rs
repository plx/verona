//! Append-only, single-writer checkpoints and conservative reservations (#549).

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use verona_config::lock::FileLock;
use verona_decision::{
    eval::{
        policy::Policy,
        run::{Identity, Job, JobId, Observation, Plan, Status},
    },
    question::{DecisionQuestion, DecisionState},
};
use verona_types::{Blake3Digest, time::Timestamp};

use super::{Limits, worker::request_digest};

// The published text context window is a conservative bound on input usage.
// A failed request without an observed count retains the entire reservation.
const SNAP_WINDOW: u64 = 393_216;

#[derive(Debug, Default, Copy, Clone, Serialize, Deserialize)]
struct Credit {
    requests: u64,
    tokens: u64,
}

impl Credit {
    fn reserve(limits: &Limits) -> Self {
        let requests = u64::from(limits.attempts);
        Self {
            requests,
            tokens: requests * limits.tokens_per_attempt(),
        }
    }

    fn add(&mut self, other: Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.tokens = self.tokens.saturating_add(other.tokens);
    }

    fn remaining_charge(self, observation: &Observation<JobId>) -> Result<Self> {
        let requests = u64::try_from(observation.attempts.len())?;
        ensure!(
            requests <= self.requests,
            "attempt count exceeds reservation"
        );
        let window = self.tokens.checked_div(self.requests).unwrap_or_default();
        let mut tokens = requests * window;
        if let Some((input, output)) = observation.tokens {
            ensure!(requests > 0, "usage without an attempt");
            tokens = tokens - window + u64::from(input) + u64::from(output);
        }
        Ok(Self { requests, tokens })
    }
}

impl Limits {
    fn tokens_per_attempt(&self) -> u64 {
        if self.live { SNAP_WINDOW } else { 0 }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Run {
        started_ms: Timestamp,
        freeze: Blake3Digest,
        plan: Plan,
        limits: Limits,
    },
    Reserved {
        id: JobId,
        freeze: Blake3Digest,
        started_ms: Timestamp,
        identity: Box<Identity>,
        policy: Policy,
        questions: Vec<DecisionQuestion>,
        state: DecisionState,
        request_hash: Option<Blake3Digest>,
        credit: Credit,
    },
    Observed {
        observation: Box<Observation<JobId>>,
    },
}

impl Event {
    fn checksum(&self) -> Result<Blake3Digest, serde_json::Error> {
        Ok(Blake3Digest::of(&serde_json::to_vec(self)?))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    checksum: Blake3Digest,
    event: Event,
}

pub(super) struct Ledger {
    lock: FileLock,
    spent: Credit,
    current_run: Option<(Blake3Digest, Plan)>,
    pending: BTreeMap<JobId, Credit>,
    freezes: BTreeMap<JobId, Blake3Digest>,
    pub(super) records: BTreeMap<JobId, Observation<JobId>>,
}

impl Ledger {
    pub(super) fn open(path: &Path, write: bool) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(write).create(write).append(write);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path).context("opening evaluation log")?;
        if write {
            file.try_lock()
                .context("another process holds the evaluation log")?;
        } else {
            file.try_lock_shared()
                .context("evaluation log is being written")?;
        }
        let mut ledger = Self {
            lock: FileLock::new(file),
            spent: Credit::default(),
            current_run: None,
            pending: BTreeMap::new(),
            freezes: BTreeMap::new(),
            records: BTreeMap::new(),
        };
        let mut reader = BufReader::new(ledger.lock.file().try_clone()?);
        let mut offset = 0_u64;
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let read = reader.read_until(b'\n', &mut bytes)?;
            if read == 0 {
                break;
            }
            if bytes.last() != Some(&b'\n') {
                // No call can start until its newline and reservation are synced.
                // Never truncate a foreign/empty log or any committed line.
                ensure!(offset > 0, "unrecognized or incomplete first log record");
                if write {
                    ledger.lock.file().set_len(offset)?;
                    ledger.lock.file().sync_data()?;
                }
                break;
            }
            let line: Line = serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid evaluation record at byte {offset}"))?;
            ensure!(
                line.checksum == line.event.checksum()?,
                "evaluation checksum mismatch at byte {offset}"
            );
            ensure!(
                offset > 0 || matches!(line.event, Event::Run { .. }),
                "evaluation log needs a run header"
            );
            ledger.apply(line.event)?;
            offset += u64::try_from(read)?;
        }
        Ok(ledger)
    }

    fn apply(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Run { freeze, plan, .. } => {
                plan.validate_header()?;
                self.current_run = Some((freeze, plan));
            }
            Event::Reserved {
                id,
                freeze,
                credit,
                identity,
                started_ms,
                state,
                questions,
                policy,
                request_hash,
            } => {
                let (current_freeze, plan) =
                    self.current_run.as_ref().context("missing run header")?;
                ensure!(
                    *current_freeze == freeze
                        && identity.matches(id, plan, &state, &questions, policy)?
                        && request_hash.is_none_or(|expected| {
                            request_digest(&state, &questions) == Some(expected)
                        }),
                    "inconsistent reserved experiment"
                );
                ensure!(!self.complete(&id), "duplicate evaluation reservation");
                self.spent.add(credit);
                self.pending.insert(id, credit);
                self.freezes.insert(id, freeze);
                let mut uncertain = Observation::empty(id, Status::Uncertain);
                uncertain.started_ms = started_ms;
                self.records.insert(id, uncertain);
            }
            Event::Observed { observation } => {
                let id = &observation.id;
                if observation.status == Status::Skipped {
                    ensure!(!self.complete(id), "cannot skip a reserved experiment");
                } else {
                    let credit = self
                        .pending
                        .remove(id)
                        .context("observation without reservation")?;
                    let actual = credit.remaining_charge(&observation)?;
                    self.spent.requests -= credit.requests;
                    self.spent.tokens -= credit.tokens;
                    self.spent.add(actual);
                }
                self.records.insert(*id, *observation);
            }
        }
        Ok(())
    }

    fn append(&mut self, event: Event) -> Result<()> {
        let checksum = event.checksum()?;
        let line = Line { checksum, event };
        let mut bytes = serde_json::to_vec(&line)?;
        bytes.push(b'\n');
        self.apply(line.event)?;
        let mut file = self.lock.file();
        file.write_all(&bytes)?;
        file.sync_data()?;
        Ok(())
    }

    pub(super) fn bind_holdout(&self, jobs: &[Job], freeze: Blake3Digest) -> Result<()> {
        for job in jobs {
            if let Some(old) = self.freezes.get(&job.id) {
                ensure!(
                    *old == freeze,
                    "cannot reuse a holdout under a different freeze"
                );
            }
        }
        Ok(())
    }

    /// Appends the header of a run that started at `now`.
    pub(super) fn start(
        &mut self,
        plan: &Plan,
        freeze: Blake3Digest,
        limits: &Limits,
        now: Timestamp,
    ) -> Result<()> {
        self.append(Event::Run {
            started_ms: now,
            freeze,
            plan: plan.clone(),
            limits: *limits,
        })
    }

    pub(super) fn complete(&self, id: &JobId) -> bool {
        self.records
            .get(id)
            .is_some_and(|obs| obs.status != Status::Skipped)
    }

    pub(super) fn fits(&self, limits: &Limits) -> bool {
        let mut cost = self.spent;
        cost.add(Credit::reserve(limits));
        cost.requests <= limits.requests && cost.tokens <= limits.tokens
    }

    /// Reserves `job`'s budget before it starts at `now`.
    pub(super) fn reserve(
        &mut self,
        job: &Job,
        freeze: Blake3Digest,
        limits: &Limits,
        request_hash: Option<Blake3Digest>,
        now: Timestamp,
    ) -> Result<()> {
        let questions = job.policy.questions();
        let credit = if questions.is_empty() {
            Credit::default()
        } else {
            Credit::reserve(limits)
        };
        self.append(Event::Reserved {
            id: job.id,
            freeze,
            started_ms: now,
            identity: Box::new(job.identity.clone()),
            policy: job.policy,
            questions,
            state: job.state.clone(),
            request_hash,
            credit,
        })
    }

    pub(super) fn finish(&mut self, observation: Observation<JobId>) -> Result<()> {
        self.append(Event::Observed {
            observation: Box::new(observation),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_decision::eval::Corpus;

    #[test]
    fn a_resealed_run_cannot_repeat_a_strategy() -> Result<()> {
        let old = include_str!("../../../verona-testkit/tests/decision-evaluation/ledger-v1.jsonl");
        let first = old.lines().next().unwrap();
        let mut header: Line = serde_json::from_str(first)?;
        let Event::Run { plan, .. } = &mut header.event else {
            panic!("missing run header");
        };
        plan.policies.push(plan.policies[0]);
        header.checksum = header.event.checksum()?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        std::fs::write(
            &path,
            old.replacen(first, &serde_json::to_string(&header)?, 1),
        )?;
        let Err(error) = Ledger::open(&path, false) else {
            panic!("accepted duplicate strategy");
        };
        assert!(error.to_string().contains("duplicate policy"), "{error}");
        Ok(())
    }

    #[test]
    fn an_inherited_descriptor_cannot_keep_the_evaluation_log_locked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        for write in [true, false] {
            let owner = Ledger::open(&path, write)?;
            // Model a launch between fork and exec without depending on its timing.
            let inherited = owner.lock.file().try_clone()?;
            let Err(error) = Ledger::open(&path, true) else {
                panic!("opened a locked evaluation log");
            };
            assert_eq!(
                error.to_string(),
                "another process holds the evaluation log"
            );
            drop(owner);
            Ledger::open(&path, true)?;
            drop(inherited);
        }
        Ok(())
    }

    // Captured with the string-based writer at d6a3e3ed before #1002.
    // Rebuild from the seed to pin identity field order and every checksum.
    #[test]
    fn evaluation_writer_keeps_frozen_ledger_bytes() -> Result<()> {
        use verona_decision::{
            eval::{policy::Strategy, run::Selection},
            subq::SubqBackend,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log");
        let corpus: Corpus = serde_json::from_str(include_str!(
            "../../../verona-testkit/tests/decision-evaluation/seed-v1.json"
        ))?;
        let now = Timestamp::from_millis(500);
        for (source, strategy, status) in [
            (
                include_str!("../../../verona-testkit/tests/decision-evaluation/smoke-plan.json"),
                Strategy::Deterministic,
                Status::Answered,
            ),
            (
                include_str!("../../../verona-testkit/tests/decision-evaluation/snap-plan.json"),
                Strategy::Direct,
                Status::Cancelled,
            ),
        ] {
            let mut plan: Plan = serde_json::from_str(source)?;
            plan.cases = vec![Selection::new("c1")];
            plan.policies.retain(|policy| policy.strategy() == strategy);
            let freeze = plan.freeze(&corpus)?;
            let job = &plan.jobs(&corpus)?[0];
            let live = strategy == Strategy::Direct;
            let limits = Limits {
                live,
                tokens: SNAP_WINDOW,
                requests: 1,
                concurrency: 1,
                attempts: 1,
                timeout_ms: verona_decision::subq::SubqTimeout::new(1000).unwrap(),
                stop_unix: live.then(|| Timestamp::from_unix_secs(1)),
            };
            // Only encode the request. No backend, credentials or network.
            let request_hash = live.then(|| {
                let body = SubqBackend::request_body(&job.state, &job.policy.questions()).unwrap();
                Blake3Digest::of(&body)
            });
            let mut log = Ledger::open(&path, true)?;
            log.start(&plan, freeze, &limits, now)?;
            log.reserve(job, freeze, &limits, request_hash, now)?;
            let mut record = job.empty(status);
            record.started_ms = now;
            record.ended_ms = now;
            log.finish(record)?;
        }
        assert_eq!(
            std::fs::read_to_string(path)?,
            include_str!("../../../verona-testkit/tests/decision-evaluation/ledger-v1.jsonl")
        );
        Ok(())
    }

    #[test]
    fn restart_preserves_failures_and_every_unmetered_attempt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("observations");
        let corpus: Corpus = serde_json::from_str(include_str!(
            "../../../verona-testkit/tests/decision-evaluation/seed-v1.json"
        ))?;
        let plan: Plan = serde_json::from_str(include_str!(
            "../../../verona-testkit/tests/decision-evaluation/snap-plan.json"
        ))?;
        let freeze = plan.freeze(&corpus)?;
        let jobs = plan.jobs(&corpus)?;
        let limits = Limits {
            live: true,
            tokens: 6 * SNAP_WINDOW,
            requests: 6,
            concurrency: 2,
            attempts: 3,
            timeout_ms: verona_decision::subq::SubqTimeout::new(1000).unwrap(),
            stop_unix: Some(Timestamp::from_unix_secs(1)),
        };
        let now = Timestamp::from_millis(500);
        {
            let mut log = Ledger::open(&path, true)?;
            log.start(&plan, freeze, &limits, now)?;
            log.reserve(&jobs[1], freeze, &limits, None, now)?;
            assert!(log.fits(&limits));
            log.reserve(&jobs[2], freeze, &limits, None, now)?;
            assert!(!log.fits(&limits));
            let mut failure = jobs[1].empty(Status::RateLimited);
            failure.attempts = vec![serde_json::json!({"status":429}); 2];
            log.finish(failure)?;
            // The second reservation has no completion at the crash boundary.
        }
        let log = Ledger::open(&path, true)?;
        assert_eq!(log.spent.requests, 5);
        assert_eq!(log.spent.tokens, 5 * SNAP_WINDOW);
        assert!(log.complete(&jobs[1].id) && log.complete(&jobs[2].id));
        assert_eq!(log.records[&jobs[1].id].status, Status::RateLimited);
        assert_eq!(log.records[&jobs[2].id].status, Status::Uncertain);
        assert_eq!(log.records[&jobs[2].id].started_ms, now);
        assert!(!log.fits(&Limits {
            requests: 8,
            ..limits
        }));
        assert!(!log.fits(&Limits {
            tokens: 8 * SNAP_WINDOW,
            ..limits
        }));
        assert!(log.fits(&Limits {
            requests: 8,
            tokens: 8 * SNAP_WINDOW,
            ..limits
        }));
        Ok(())
    }

    #[test]
    fn measured_usage_replaces_only_the_last_attempt_reservation() -> Result<()> {
        let credit = Credit {
            requests: 3,
            tokens: 3 * SNAP_WINDOW,
        };
        let mut record =
            Observation::empty(JobId::from(Blake3Digest::of(b"trial")), Status::Timeout);
        record.attempts = vec![serde_json::json!({}); 2];
        record.tokens = Some((412, 0));
        let charged = credit.remaining_charge(&record)?;
        assert_eq!(charged.requests, 2);
        assert_eq!(charged.tokens, SNAP_WINDOW + 412);
        record.attempts.clear();
        assert!(credit.remaining_charge(&record).is_err());
        Ok(())
    }
}
