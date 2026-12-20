//! Compile the public macros from an independent, renamed consumer (#1059, #1062).

use std::process::Command;

#[test]
fn downstream_diagnostics_and_expansion() {
    #[expect(
        clippy::disallowed_methods,
        reason = "#1059 launches the repository's fixed offline compiler test driver"
    )]
    let status = Command::new("python3")
        .arg("tests/ui/check.py")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("the logging UI tests use Python 3.8+");
    assert!(status.success(), "logging UI tests failed with {status}");
}
