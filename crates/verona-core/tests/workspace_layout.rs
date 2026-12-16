//! Checks the workspace layout rules from `AGENTS.md`.
//!
//! These tests read `cargo metadata` for the whole workspace, so they guard
//! every crate, not just `verona-core`:
//!
//! - Leaf crates never depend on `verona-core`.
//! - `verona-model` and `verona-content` depend on nothing in the workspace
//!   except each other, and only on dependencies that do no I/O.
//! - `verona-cli` is the only binary crate, and its binary is named `verona`.
//! - Every crate opts into the workspace lints.

#![expect(
    clippy::disallowed_methods,
    reason = "the tests run cargo metadata with the CARGO that runs them"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Dependencies the pure crates (`verona-model`, `verona-content`) may use.
/// None of them does I/O. Extend this list deliberately.
const PURE_ALLOWED: &[&str] = &[
    "serde",
    "serde_json",
    "uuid",
    "ulid",
    "blake3",
    "thiserror",
    "proptest",
    "verona-model",
    "verona-content",
];

fn metadata() -> Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata runs");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON")
}

fn packages(meta: &Value) -> &[Value] {
    meta["packages"].as_array().expect("packages array")
}

fn name(pkg: &Value) -> &str {
    pkg["name"].as_str().expect("package name")
}

fn dep_names(pkg: &Value) -> BTreeSet<&str> {
    pkg["dependencies"]
        .as_array()
        .expect("dependencies array")
        .iter()
        .map(|d| d["name"].as_str().expect("dependency name"))
        .collect()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn every_crate_in_crates_dir_is_a_workspace_member() {
    let meta = metadata();
    let members: BTreeSet<&str> = packages(&meta).iter().map(name).collect();
    let dirs: Vec<String> = std::fs::read_dir(workspace_root().join("crates"))
        .expect("crates dir")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        dirs.len() >= 39,
        "expected the full crate map, found {dirs:?}"
    );
    for dir in &dirs {
        assert!(
            members.contains(dir.as_str()),
            "{dir} is not a workspace member"
        );
    }
}

#[test]
fn leaf_crates_never_depend_on_core() {
    let meta = metadata();
    for pkg in packages(&meta) {
        let n = name(pkg);
        if n == "verona-core" || n == "verona-cli" {
            continue;
        }
        assert!(
            !dep_names(pkg).contains("verona-core"),
            "{n} depends on verona-core"
        );
    }
}

#[test]
fn model_and_content_stay_pure() {
    let meta = metadata();
    for pkg in packages(&meta) {
        let n = name(pkg);
        if n != "verona-model" && n != "verona-content" {
            continue;
        }
        for dep in dep_names(pkg) {
            assert!(
                PURE_ALLOWED.contains(&dep),
                "{n} depends on {dep}, which is not on the no-I/O allowlist"
            );
        }
    }
}

#[test]
fn cli_is_the_only_binary_and_is_named_verona() {
    let meta = metadata();
    let mut bins = Vec::new();
    for pkg in packages(&meta) {
        for target in pkg["targets"].as_array().expect("targets array") {
            let kinds = target["kind"].as_array().expect("kind array");
            if kinds.iter().any(|k| k == "bin") {
                bins.push((name(pkg), target["name"].as_str().expect("target name")));
            }
        }
    }
    assert_eq!(bins, vec![("verona-cli", "verona")]);
}

#[test]
fn every_crate_uses_workspace_lints() {
    let meta = metadata();
    for pkg in packages(&meta) {
        let manifest = pkg["manifest_path"].as_str().expect("manifest path");
        let text = std::fs::read_to_string(manifest).expect("read manifest");
        let doc: toml::Table = text.parse().expect("manifest parses");
        let workspace_lints = doc
            .get("lints")
            .and_then(|l| l.get("workspace"))
            .and_then(toml::Value::as_bool);
        assert_eq!(
            workspace_lints,
            Some(true),
            "{} does not set lints.workspace = true",
            name(pkg)
        );
    }
}
