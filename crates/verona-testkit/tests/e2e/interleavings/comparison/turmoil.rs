//! The existing #289 simulation and a bounded Proptest driver for #525.

use super::*;
use proptest::test_runner::{Config, RngSeed, TestError, TestRunner};

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Case {
    seed: u64,
    plan: Plan,
}

fn run(case: &Case, reorder: bool) -> Observation {
    let start = Instant::now();
    let (mut trial, actors) = Trial::new(case.plan, reorder);
    let result = simulation::run(
        case.seed,
        LIMIT,
        |sim| {
            for (name, actor) in actors {
                sim.client(name, actor);
            }
        },
        |step| trial.observe(step.tick),
    )
    .map_err(|e| e.source)
    .and_then(|_| trial.finish());
    let report = trial.report(case.seed, result);
    record(&report, &Value::Null, start.elapsed());
    report
}

fn shrink(seed: u64) {
    let strategy = (
        1u8..=3,
        1u8..=3,
        any::<bool>(),
        0usize..3,
        any::<bool>(),
        0u64..=255,
    )
        .prop_map(
            |(messages, interrupts, defer_repeats, d, succeed, seed)| Case {
                seed,
                plan: Plan {
                    messages,
                    interrupts,
                    defer_repeats,
                    delay_ms: [6, 12, 24][d],
                    succeed,
                },
            },
        );
    let mut runner = TestRunner::new(Config {
        cases: 32,
        rng_seed: RngSeed::Fixed(seed),
        failure_persistence: None,
        max_shrink_iters: 64,
        ..Config::default()
    });
    let outcome = runner.run(&strategy, |case| {
        let report = run(&case, false);
        if let Some(id) = report.identity {
            return Err(TestCaseError::fail(id));
        }
        Ok(())
    });
    let Err(TestError::Fail(reason, case)) = outcome else {
        panic!("expected a reduced failure, got {outcome:?}");
    };
    assert_eq!(reason.to_string(), "input-lost-during-cleanup");
    assert_eq!(
        run(&case, false).identity,
        Some("input-lost-during-cleanup")
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    Batch(Vec<Case>),
    Reorder(Case),
    Shrink(u64),
    Timed {
        seconds: u64,
        first: u64,
        plans: Vec<Plan>,
    },
}

pub(super) fn batch(request: &[u8]) {
    match serde_json::from_slice(request).expect("request") {
        Request::Batch(cases) => {
            for case in cases {
                run(&case, false);
            }
        }
        Request::Reorder(case) => {
            run(&case, true);
        }
        Request::Shrink(seed) => shrink(seed),
        Request::Timed {
            seconds,
            first,
            plans,
        } => {
            let start = Instant::now();
            for (seed, plan) in (first..).zip(plans.into_iter().cycle()) {
                if start.elapsed() >= Duration::from_secs(seconds) {
                    break;
                }
                run(&Case { seed, plan }, false);
            }
        }
    }
}
