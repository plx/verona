//! Checks the workspace layout rules from `AGENTS.md`.
//!
//! These tests read `cargo metadata` for the whole workspace, so they guard
//! every crate, not just `verona-core`:
//!
//! - Leaf crates never depend on `verona-core`.
//! - `verona-types` depends on nothing in the workspace, and only on the
//!   no-I/O dependencies in [`TYPES_ALLOWED`], so every crate may depend on
//!   it.
//! - `verona-model` and `verona-content` depend on nothing in the workspace
//!   except each other and `verona-types`, and only on the no-I/O
//!   dependencies in [`PURE_ALLOWED`].
//! - No Rust source file of `verona-model` or `verona-content` names
//!   `SystemClock`, the one wall-clock reader in `verona-types`. They take a
//!   `Clock` from their caller instead.
//! - Every external entry on those two lists is used by a crate the list
//!   governs, so the lists cannot go stale.
//! - `verona-cli` is the only binary crate, and its binary is named `verona`.
//! - Every crate opts into the workspace lints.
//! - Some member uses every `[workspace.dependencies]` entry, unless
//!   `WORKSPACE_DEPENDENCY_ALLOWED` lists it with a reason.
//! - Test helpers stay out of production builds: only `verona-testkit` may
//!   enable a test feature through a normal or build dependency, or depend on
//!   `verona-testkit` that way.
//! - Every crate has an `AGENTS.md` under 3 KiB, a `REVIEW.md`, and a
//!   `CLAUDE.md` that holds only `@AGENTS.md`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// The crates that [`PURE_ALLOWED`] governs.
const PURE_CRATES: &[&str] = &["verona-model", "verona-content"];

/// Dependencies the pure crates (`verona-model`, `verona-content`) may use.
/// None of them does I/O. Extend this list deliberately.
///
/// The workspace entries are permissions: a pure crate may depend on them
/// whether or not one does yet. Every other entry must be used by a pure
/// crate.
const PURE_ALLOWED: &[&str] = &[
    "serde",
    "serde_json",
    "uuid",
    "blake3",
    "thiserror",
    "proptest",
    "verona-model",
    "verona-content",
    "verona-types",
];

/// Features that switch on test helpers or replay fixtures. Only a
/// `[dev-dependencies]` entry may enable one.
const TEST_FEATURES: &[&str] = &["test-support", "replay", "testing", "test-util"];

/// The test kit. It is only ever a dev-dependency, so it may use the test
/// features of the crates it wraps.
const TESTKIT: &str = "verona-testkit";

/// The crate that [`TYPES_ALLOWED`] governs.
const TYPES_CRATE: &str = "verona-types";

/// Dependencies of any kind that `verona-types` may use. None of them does
/// I/O, and none is in the workspace. A later issue that needs another
/// no-I/O dependency here (for example `blake3`, `url` or `secrecy`) adds it
/// to this list in its own PR.
const TYPES_ALLOWED: &[&str] = &["serde", "serde_json", "thiserror"];

/// `[workspace.dependencies]` entries that no member uses, each with the
/// reason it stays. Cargo's `unused_workspace_dependencies` lint cannot exempt
/// a single entry, so `every_workspace_dependency_is_used` checks the rule
/// instead. That test fails when a member starts to use a listed entry, so
/// remove the entry from this list then.
const WORKSPACE_DEPENDENCY_ALLOWED: &[(&str, &str)] = &[(
    "verona-provider-cloud",
    "docs/testing/bedrock.md tells workspace members to depend on it with `workspace = true`",
)];
/// A crate's `AGENTS.md` stays under this size, so that the root file and a
/// crate's file fit well inside the 32 KiB that Codex and Verona load.
const AGENT_NOTES_MAX_BYTES: u64 = 3 * 1024;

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

/// The workspace package named `wanted`.
fn package<'a>(meta: &'a Value, wanted: &str) -> &'a Value {
    packages(meta)
        .iter()
        .find(|pkg| name(pkg) == wanted)
        .unwrap_or_else(|| panic!("{wanted} is not a workspace member"))
}

/// Fails if an external entry of `allowed` is a dependency of none of
/// `governed`. Entries that name a workspace crate are permissions and may
/// go unused.
fn assert_no_stale_entries(meta: &Value, list: &str, allowed: &[&str], governed: &[&str]) {
    let members: BTreeSet<&str> = packages(meta).iter().map(name).collect();
    let used: BTreeSet<&str> = governed
        .iter()
        .flat_map(|crate_name| dep_names(package(meta, crate_name)))
        .collect();
    for entry in allowed {
        if members.contains(entry) {
            continue;
        }
        assert!(
            used.contains(entry),
            "{entry} is on {list}, but none of {governed:?} depends on it; remove it from the list"
        );
    }
}

/// The directory that holds `pkg`'s manifest.
fn crate_dir(pkg: &Value) -> PathBuf {
    Path::new(pkg["manifest_path"].as_str().expect("manifest path"))
        .parent()
        .expect("manifest has a parent directory")
        .to_path_buf()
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
        dirs.len() >= 40,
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
    for n in PURE_CRATES {
        for dep in dep_names(package(&meta, n)) {
            assert!(
                PURE_ALLOWED.contains(&dep),
                "{n} depends on {dep}, which is not on the no-I/O allowlist"
            );
        }
    }
}

/// Every `.rs` file under `dir`, at any depth.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in
            std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn pure_crates_never_name_the_system_clock() {
    let meta = metadata();
    for n in PURE_CRATES {
        let files = rust_files(&crate_dir(package(&meta, n)));
        assert!(!files.is_empty(), "{n} has no Rust source files");
        for file in files {
            let text = std::fs::read_to_string(&file)
                .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
            assert!(
                !text.contains("SystemClock"),
                "{} names SystemClock, but {n} must take a Clock from its caller",
                file.display()
            );
        }
    }
}

#[test]
fn types_depends_on_nothing_in_the_workspace() {
    let meta = metadata();
    for dep in dep_names(package(&meta, TYPES_CRATE)) {
        assert!(
            !dep.starts_with("verona-"),
            "{TYPES_CRATE} depends on {dep}, but it may depend on nothing in the workspace"
        );
        assert!(
            TYPES_ALLOWED.contains(&dep),
            "{TYPES_CRATE} depends on {dep}, which is not on TYPES_ALLOWED"
        );
    }
}

#[test]
fn allowlists_name_only_dependencies_in_use() {
    let meta = metadata();
    assert_no_stale_entries(&meta, "PURE_ALLOWED", PURE_ALLOWED, PURE_CRATES);
    assert_no_stale_entries(&meta, "TYPES_ALLOWED", TYPES_ALLOWED, &[TYPES_CRATE]);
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

#[test]
fn every_crate_has_agent_and_review_notes() {
    let meta = metadata();
    for pkg in packages(&meta) {
        let n = name(pkg);
        let dir = crate_dir(pkg);
        assert!(dir.join("REVIEW.md").is_file(), "{n} has no REVIEW.md");
        let agents = std::fs::metadata(dir.join("AGENTS.md"))
            .unwrap_or_else(|e| panic!("{n} has no readable AGENTS.md: {e}"));
        assert!(
            agents.is_file() && agents.len() < AGENT_NOTES_MAX_BYTES,
            "{n}'s AGENTS.md must be a file under {AGENT_NOTES_MAX_BYTES} bytes"
        );
        let claude = std::fs::read_to_string(dir.join("CLAUDE.md"))
            .unwrap_or_else(|e| panic!("{n} has no readable CLAUDE.md: {e}"));
        assert_eq!(
            claude.trim_end(),
            "@AGENTS.md",
            "{n}'s CLAUDE.md must hold only `@AGENTS.md`, as the root CLAUDE.md does"
        );
    }
}
