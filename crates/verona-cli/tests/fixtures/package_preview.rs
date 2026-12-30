//! Synthetic package and headless oracle for preview tests (#1595, #1642).

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use tempfile::TempDir;

pub(super) const LABEL: &str = "@workspace//review:command";
pub(super) const VALUES: &str = r#"{"path":"src/retry.rs","depth":"quick"}"#;
pub(super) const REVIEW: &str = r#"---
description: Review a source file for retry behavior.
parameters: ":inputs"
caller: user
placement: scope
goal: "Review retries in {{ params.path }}"
manuals: [":advanced"]
tool_grants: [read]
role: reviewer
result_contract: ":findings"
---
Inspect {{ params.path }} at {{ params.depth }} depth.
Cite the lines supporting each finding."#;

pub(super) struct Fixture {
    pub(super) temp: TempDir,
    pub(super) repo: PathBuf,
    pub(super) package: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().canonicalize().unwrap().join("repo");
        let package = repo.join(".verona/packages/review");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("package.yaml"),
            r"
version: 1
resources:
  command: {kind: command, source: COMMAND.md, public: true}
  inputs: {kind: schema, source: inputs.json}
  findings: {kind: schema, source: findings.json}
  advanced: {kind: manual, source: MANUAL.md}
",
        )
        .unwrap();
        fs::write(package.join("COMMAND.md"), REVIEW).unwrap();
        fs::write(
            package.join("MANUAL.md"),
            "---\nname: advanced\ndescription: Read first.\n---\nPrivate {{ broken",
        )
        .unwrap();
        fs::write(
            package.join("inputs.json"),
            r#"{
            "type":"object", "additionalProperties":false, "required":["path","depth"],
            "properties":{"path":{"type":"string","minLength":1},
                          "depth":{"type":"string","enum":["quick","thorough"]}}
        }"#,
        )
        .unwrap();
        fs::write(
            package.join("findings.json"),
            r#"{
            "type":"object","additionalProperties":false,"required":["summary","lines"],
            "properties":{"summary":{"type":"string"},
                          "lines":{"type":"array","items":{"type":"integer","minimum":1}}}
        }"#,
        )
        .unwrap();
        Self {
            temp,
            repo,
            package,
        }
    }

    pub(super) fn run(&self, placement: &str, params: &str, flags: &[&str]) -> Output {
        Command::new(verona_testkit::binary_path!("verona"))
            .env_clear()
            .current_dir(&self.repo)
            .env("VERONA_HOME", self.temp.path().join("verona"))
            .env("HOME", self.temp.path().join("home"))
            .args([
                "commands",
                "preview",
                LABEL,
                "--packages",
                ".verona/packages",
                "--placement",
                placement,
                "--params",
                params,
            ])
            .args(flags)
            .output()
            .unwrap()
    }

    pub(super) fn preview(&self, placement: &str, params: &str) -> Value {
        let output = self.run(placement, params, &["--json"]);
        assert!(
            output.status.success(),
            "preview exited with {}",
            output.status
        );
        assert!(output.stderr.is_empty(), "unexpected preview diagnostics");
        serde_json::from_slice(&output.stdout).unwrap()
    }
}
