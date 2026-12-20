//! Compile the public macros from an independent, renamed consumer (#1059, #1061, #1062).

use std::process::Command;

#[test]
fn downstream_diagnostics_and_expansion() {
    // Only request the extra offline builds after Cargo has fetched all
    // three integrations. Each consumer then opts in independently.
    let integrations = cfg!(all(
        feature = "http",
        feature = "uuid",
        feature = "model-ids"
    ));
    #[expect(
        clippy::disallowed_methods,
        reason = "#1059 launches the repository's fixed offline compiler test driver"
    )]
    let status = Command::new("python3")
        .arg("tests/ui/check.py")
        .args(integrations.then_some("--integrations"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("the logging UI tests use Python 3.8+");
    assert!(status.success(), "logging UI tests failed with {status}");
}
