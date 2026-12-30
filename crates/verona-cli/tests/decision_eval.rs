//! Run the testkit's evaluation scenarios against the actual CLI (#549).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

#[path = "../../verona-testkit/tests/decision-evaluation/runner.rs"]
mod runner;

#[test]
fn a_cutoff_outside_zero_to_one_is_a_usage_error() {
    for (flag, value) in [
        ("--min-probability", "1.5"),
        ("--min-confidence", "high"),
        ("--min-confidence", "NaN"),
    ] {
        let mut args = vec!["--min-probability", "0.9", "--min-confidence", "0.8"];
        let index = args.iter().position(|arg| *arg == flag).unwrap();
        args[index + 1] = value;
        let output = std::process::Command::new(verona_testkit::binary_path!("verona"))
            .args([
                "decision-eval",
                "replay",
                "--corpus",
                "absent",
                "--plan",
                "absent",
            ])
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{flag} {value}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "threshold \"{value}\" is not a number between 0 and 1"
            )),
            "{stderr}"
        );
    }
}
