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
//! - Test helpers stay out of production builds: only `verona-testkit` may
//!   enable a test feature through a normal or build dependency, or depend on
//!   `verona-testkit` that way.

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

/// Features that switch on test helpers or replay fixtures. Only a
/// `[dev-dependencies]` entry may enable one.
const TEST_FEATURES: &[&str] = &["test-support", "replay", "testing", "test-util"];

/// The test kit. It is only ever a dev-dependency, so it may use the test
/// features of the crates it wraps.
const TESTKIT: &str = "verona-testkit";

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

#[test]
fn only_dev_dependencies_enable_test_features() {
    let meta = metadata();
    let mut found = Vec::new();
    for pkg in packages(&meta) {
        let n = name(pkg);
        if n == TESTKIT {
            continue;
        }
        for dep in pkg["dependencies"].as_array().expect("dependencies array") {
            let kind = dep["kind"].as_str().unwrap_or("normal");
            if kind == "dev" {
                continue;
            }
            let dep_name = dep["name"].as_str().expect("dependency name");
            if dep_name == TESTKIT {
                found.push(format!("{n} has a {kind} dependency on {TESTKIT}"));
            }
            for feature in dep["features"].as_array().expect("features array") {
                let feature = feature.as_str().expect("feature name");
                if TEST_FEATURES.contains(&feature) {
                    found.push(format!(
                        "{n} enables {dep_name}/{feature} through a {kind} dependency"
                    ));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "move these to [dev-dependencies]: {found:#?}"
    );
}
