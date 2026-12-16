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
//! - Some member uses every `[workspace.dependencies]` entry, unless
//!   `WORKSPACE_DEPENDENCY_ALLOWED` lists it with a reason.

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

/// `[workspace.dependencies]` entries that no member uses, each with the
/// reason it stays. Cargo's `unused_workspace_dependencies` lint cannot exempt
/// a single entry, so `every_workspace_dependency_is_used` checks the rule
/// instead. That test fails when a member starts to use a listed entry, so
/// remove the entry from this list then.
const WORKSPACE_DEPENDENCY_ALLOWED: &[(&str, &str)] = &[(
    "verona-provider-cloud",
    "docs/testing/bedrock.md tells workspace members to depend on it with `workspace = true`",
)];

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
fn every_workspace_dependency_is_used() {
    let text =
        std::fs::read_to_string(workspace_root().join("Cargo.toml")).expect("read root manifest");
    let root: toml::Table = text.parse().expect("root manifest parses");
    let entries = root
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
        .expect("[workspace.dependencies] table");

    // Every dependency a member declares, as (key, package). `cargo metadata`
    // lists normal, dev, build and target-specific dependencies together,
    // and gives a renamed dependency's key as `rename`.
    let meta = metadata();
    let declared: BTreeSet<(&str, &str)> = packages(&meta)
        .iter()
        .flat_map(|pkg| pkg["dependencies"].as_array().expect("dependencies array"))
        .map(|d| {
            let package = d["name"].as_str().expect("dependency name");
            (d["rename"].as_str().unwrap_or(package), package)
        })
        .collect();

    let mut unused = Vec::new();
    let mut stale = Vec::new();
    for (key, entry) in entries {
        // A renamed entry (`package = "..."`) depends on that package.
        let package = entry
            .get("package")
            .and_then(toml::Value::as_str)
            .unwrap_or(key);
        let used = declared.contains(&(key.as_str(), package));
        let allowed = WORKSPACE_DEPENDENCY_ALLOWED
            .iter()
            .any(|(name, _)| *name == key.as_str());
        if !used && !allowed {
            unused.push(key.as_str());
        } else if used && allowed {
            stale.push(key.as_str());
        }
    }
    for (name, _) in WORKSPACE_DEPENDENCY_ALLOWED {
        assert!(
            entries.contains_key(*name),
            "WORKSPACE_DEPENDENCY_ALLOWED lists {name}, which is not in [workspace.dependencies]"
        );
    }
    assert!(
        unused.is_empty(),
        "no workspace member uses these [workspace.dependencies] entries: {unused:?}. \
         Remove them, or list them in WORKSPACE_DEPENDENCY_ALLOWED with a reason"
    );
    assert!(
        stale.is_empty(),
        "a workspace member now uses these WORKSPACE_DEPENDENCY_ALLOWED entries: {stale:?}. \
         Remove them from the list"
    );
}
