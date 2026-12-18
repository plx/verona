//! Run the testkit's evaluation scenarios against the actual CLI (#549).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

#[path = "../../verona-testkit/tests/decision-evaluation/runner.rs"]
mod runner;
