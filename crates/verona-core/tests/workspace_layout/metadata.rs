//! Cargo declarations shared by layout checks and R9.dependency (#1067).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Separate projects under `crates/`, with their own manifest or build, and
/// why each stays outside the Rust source walk. Check the manifests here.
pub(crate) const OUTSIDE_WORKSPACE: &[(&str, &str)] = &[
    (
        "crates/verona-acp/tests/sdk-client/",
        "the ACP SDK oracle that `just acp-conformance` builds with its own features and lockfile",
    ),
    (
        "crates/verona-sandbox/nono/",
        "the sandbox worker, kept out of the workspace so its dependencies' features do not leak in",
    ),
    (
        "crates/verona-sandbox/tests/comparison/",
        "a manual comparison program that the nono project builds as an example",
    ),
];

pub(crate) fn metadata() -> Value {
    metadata_at(Path::new(env!("CARGO_MANIFEST_DIR")))
}

#[expect(
    clippy::disallowed_methods,
    reason = "the tests run cargo metadata with the CARGO that runs them"
)]
pub(crate) fn metadata_at(root: &Path) -> Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--no-deps", "--frozen"])
        .current_dir(root)
        .output()
        .expect("cargo metadata runs");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON")
}

pub(crate) fn packages(meta: &Value) -> &[Value] {
    meta["packages"].as_array().expect("packages array")
}

pub(crate) fn name(pkg: &Value) -> &str {
    pkg["name"].as_str().expect("package name")
}

pub(crate) fn dependencies(pkg: &Value) -> &[Value] {
    pkg["dependencies"].as_array().expect("dependencies array")
}

/// Include independent Cargo projects skipped by the Rust source walk.
/// The sandbox comparison shares the worker's manifest.
pub(crate) fn projects(root: &Path) -> impl Iterator<Item = PathBuf> {
    std::iter::once(root.to_owned()).chain(
        OUTSIDE_WORKSPACE
            .iter()
            .map(move |(dir, _)| root.join(dir))
            .filter(|dir| dir.join("Cargo.toml").is_file()),
    )
}

fn backend(package: &str) -> bool {
    matches!(package, "log" | "verona-log-macros")
        || matches!(
            package.split(['-', '_']).next(),
            Some("tracing" | "opentelemetry")
        )
}

/// Match by package name even if Cargo exposes it under a different alias.
/// Kind, target and features describe the permission. A version update alone
/// leaves it unchanged. Normalize the feature order, including forwarding
/// through the parent's [features] table (also weak dep?/feature references).
fn key(pkg: &Value, dep: &Value) -> String {
    let package = name(dep);
    let kind = dep["kind"].as_str().unwrap_or("normal");
    let defaults = if dep["uses_default_features"].as_bool().unwrap() {
        "default"
    } else {
        "no-default"
    };
    let mut key = vec![format!("{package} {kind} {defaults}")];
    if let Some(alias) = dep["rename"].as_str() {
        key.push(format!("as {alias}"));
    }
    if dep["optional"] == true {
        key.push("optional".into());
    }
    if let Some(target) = dep["target"].as_str() {
        key.push(format!("target {target:?}"));
    }
    let mut features = dep["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let alias = dep["rename"].as_str().unwrap_or(package);
    for (flag, activations) in pkg["features"].as_object().unwrap() {
        for item in activations.as_array().unwrap() {
            if let Some((dependency, feature)) = item.as_str().unwrap().split_once('/')
                && dependency.trim_end_matches('?') == alias
            {
                let weak = if dependency.ends_with('?') { "?" } else { "" };
                features.push(format!("{flag}{weak}=>{feature}"));
            }
        }
    }
    if !features.is_empty() {
        features.sort();
        key.push(features.join(","));
    }
    key.join(" ")
}

pub(crate) fn edges_in(root: &Path, meta: &Value) -> Vec<(String, String)> {
    let mut edges = Vec::new();
    for pkg in packages(meta) {
        let manifest = Path::new(pkg["manifest_path"].as_str().unwrap())
            .strip_prefix(root)
            .expect("manifest in the checkout")
            .to_string_lossy()
            .replace('\\', "/");
        for dep in dependencies(pkg) {
            if backend(name(dep)) {
                edges.push((manifest.clone(), key(pkg, dep)));
            }
        }
    }
    edges
}

/// Keep each occurrence. R9 uses the same exact exception and shrinking
/// baseline checks for these pairs as for source findings.
pub(crate) fn backend_edges() -> Vec<(String, String)> {
    let meta = metadata();
    let root = Path::new(meta["workspace_root"].as_str().unwrap());
    let mut edges = edges_in(root, &meta);
    for dir in projects(root).skip(1) {
        edges.extend(edges_in(root, &metadata_at(&dir)));
    }
    edges
}
