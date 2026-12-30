//! Explicit checkout trust answers through the real command line (#184).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn decision(root: &Path, home: &Path, flags: &[&str], answer: &str) -> (bool, String, String) {
    let mut child = Command::new(verona_testkit::binary_path!("verona"))
        .arg("trust")
        .args(["-C"])
        .arg(root)
        .args(flags)
        .env("VERONA_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start trust client");
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(answer.as_bytes()).expect("send decision");
    drop(stdin);
    let output = child.wait_with_output().expect("finish trust command");
    (
        output.status.success(),
        String::from_utf8(output.stdout).expect("stdout"),
        String::from_utf8(output.stderr).expect("stderr"),
    )
}

#[test]
fn inspect_prompt_accept_decline_and_revoke_the_checkout() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("work");
    let home = root.path().join("host");
    fs::create_dir_all(project.join(".git")).unwrap();
    fs::create_dir_all(project.join("nested")).unwrap();
    fs::create_dir_all(project.join(".verona")).unwrap();
    fs::write(
        project.join(".verona/config.toml"),
        "[trust]\ntrusted=true\n",
    )
    .unwrap();
    let status = || decision(&project, &home, &["--status"], "").1;
    assert!(status().contains("untrusted"));
    assert!(!home.exists());
    let (ok, _, prompt) = decision(&project.join("nested"), &home, &[], "");
    assert!(!ok);
    assert!(prompt.contains("Trust checkout"));
    assert!(status().contains("untrusted"));
    let (ok, _, prompt) = decision(&project, &home, &[], "invalid\n\n");
    assert!(ok);
    assert!(prompt.contains("Enter yes or no"));
    assert!(status().contains("declined"));
    assert!(decision(&project.join("nested"), &home, &[], "yes\n").0);
    assert!(status().contains(" is trusted."));
    assert!(decision(&project, &home, &["--revoke"], "").0);
    assert!(status().contains("declined"));
    root.close().unwrap();
}

/// Verona cannot tell whether the directory is a repository of its own, so it
/// must not take the one around it, and trust that (#1482).
#[cfg(unix)]
#[test]
fn a_failed_look_for_git_does_not_trust_the_repository_around_the_directory() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("work");
    let home = root.path().join("host");
    fs::create_dir_all(project.join(".git")).unwrap();
    let deep = verona_testkit::checkout::dir_without_git_lookup(&project);
    let (ok, stdout, stderr) = decision(&deep, &home, &["--yes"], "");
    assert!(!ok, "{stdout}");
    let expected = format!(
        "cannot tell whether {} is the root of a Git repository: ",
        deep.display()
    );
    assert!(stderr.contains(&expected), "{stderr}");
    let status = decision(&project, &home, &["--status"], "").1;
    assert!(status.contains("untrusted"), "{status}");
}
