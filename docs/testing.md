# Testing a change

This page helps you choose a kind of test, run it and replay a failure.
Run all commands from the repository root. They need no key and call no
live service. `just test` runs all tests except `#[ignore]` tests that need
something Bazel does not supply, such as Docker, a key or a directory for a
report. It repeats a test that passed only after one of its inputs changes.
[Building with Bazel](build.md) explains the targets.

## Choose a kind of test

Start with a plain test. Use another kind when the change needs it.

| What you change | Test | Example |
| --- | --- | --- |
| One behavior with a known result, or a bug | Plain test | [Failed commit](../crates/verona-core/tests/engine_api/store_crash.rs) |
| A rule that must hold for any input, or after any order of steps | Property test with Proptest | [Session histories](../crates/verona-model/tests/invariants.rs) |
| Code whose result can depend on which task runs first | Interleaving test with a seed and a virtual clock | [A message races an interrupt](../crates/verona-testkit/tests/e2e/interleavings.rs) |
| Signals, exit codes, process cleanup or recovery after a kill | Test with a real process | [Ctrl-C](../crates/verona-cli/tests/run/interrupt.rs) |
| A parser that reads text from a model, a provider or a file | Parser fuzz run | [Parser fuzzing](../crates/verona-testkit/tests/parser-corpus/README.md) |
| The wording of a prompt or a tool description | Scored model run | [Prompt regressions](testing/prompt-regressions.md) |

- For an interleaving test, use
  [`simulation::run`](../crates/verona-testkit/src/simulation.rs). It calls
  your check after each step of the virtual clock.
- The offline prompt run uses a fake model, so it shows only that the right
  text and tools arrive. Only a live run shows how a model reacts. It costs
  money and needs [authorization](testing/prompt-regressions.md#optional-live-headless-run).
- For the approval decision model, see
  [Decision evaluation](testing/decision-evaluation.md).

## Run one suite

Name the crate and the test target. Add part of a test's path to run fewer
tests.

```sh
bazel test //crates/verona-model:invariants_test
bazel test //crates/verona-core:engine_api_test --test_arg=store_crash
bazel test //crates/verona-core:engine_api_test --test_arg=anthropic_faults
bazel test //crates/verona-core:unit_tests --test_arg=children::tests::histories
bazel test //crates/verona-core:e2e_test --test_arg=interleavings
```

A command in these pages that keeps a report, rewrites a fixture or calls a
live service starts with `cargo test` or `bazel run`. `bazel test` keeps a test
from writing to your files, and a cached pass would skip the call.

## Run more cases

A property test runs 256 random cases, or the number in its
`proptest_config`. `PROPTEST_CASES` replaces either number:

```sh
bazel test //crates/verona-model:invariants_test --test_env=PROPTEST_CASES=2000 \
  --test_arg=invariants_hold_after_every_step
```

Add `--nocache_test_results` to draw new cases after a pass. Do this when you
add a property or change the code behind one. The variable has no effect on
tests that draw their cases from a fixed seed, such as
`the_generator_reaches_the_combinations`.

## Replay a failure

**A property test.** Proptest looks for a smaller case that still fails, so
the output can hold many panics. Read `minimal failing input` near the end.
Use the printed case, as in the next section.

Most tests save no seed under Bazel, because Proptest cannot find their source
file there. With `cargo test`, Proptest also saves the seed of a failure as a
line that starts with `cc`, and prints the path of the file. Run the same
command again, and the saved case runs first. Some tests set
`failure_persistence: None` and save no seed with Cargo either.

**An interleaving test.** Pass the seed that the failure prints:

```sh
bazel test //crates/verona-core:e2e_test --test_env=VERONA_SIM_SEED=17 \
  --test_arg=interleavings::replay_engine_seed
```

This command replays only the scenario in
[`interleavings.rs`](../crates/verona-testkit/tests/e2e/interleavings.rs).
If you write another scenario, give it a replay test like that one.

## Keep the failing case as a plain test

A seed stands for another case as soon as someone changes the generator. So
write the smallest failing case as a plain test, which calls the same checks
as the property test. Commit it with the fix. The printed case is not quite
Rust: add the type names that it leaves out, and write `vec![..]` or `&[..]`
where the type needs it. In `invariants.rs`, such a test looks like this:

```rust
#[test]
fn a_message_is_received_once() {
    let mut session = Session::new();
    for action in [Action::Receive, Action::Redeliver] {
        exercise(&mut session, action, &mut Coverage::default());
    }
}
```

For a failure that depends on the order of tasks, call the scenario with the
failing seed.

## Show that an important check can fail

When you add an important check, break the code on purpose and see that the
test fails. Then revert the fault, delete any seed file that it left, and name
the fault in your PR.

For example, `receive_message` in
[`apply.rs`](../crates/verona-model/src/apply.rs) refuses a message that the
session already has. Remove that `if` block and run the session histories:

```sh
bazel test //crates/verona-model:invariants_test --test_arg=invariants_hold_after_every_step
```

The test fails and ends with this case:

```text
minimal failing input: actions = [
    Receive,
    Redeliver,
]
```

A check that is itself complex can keep its fault as a test. In
[`store_crash.rs`](../crates/verona-core/tests/engine_api/store_crash.rs),
`the_check_rejects_a_missing_object` deletes a stored object and expects the
check to panic.

## What the tests don't cover

Four suites generate long histories or faults. Their module docs list what
they leave out:

| Suite | Some of what it leaves out |
| --- | --- |
| [Session histories](../crates/verona-model/tests/invariants.rs) | Everything outside the pure model, such as when a grant ends |
| [Crash around a write](../crates/verona-core/tests/engine_api/store_crash.rs) | Power loss, a full disk, two writers at once |
| [Broken Anthropic streams](../crates/verona-core/tests/engine_api/anthropic_faults.rs) | Other providers, TLS, several threads, the live API |
| [Two sessions that stop and reopen](../crates/verona-core/src/api/engine/children/tests/histories.rs) | A stop inside one commit, two writers at once |

Tests on a pull request never call a live provider. The
[provider smoke tests](testing/provider-smoke.md) do, and they run only after
someone approves them. [Platforms](platforms.md) lists the systems that CI
covers.
