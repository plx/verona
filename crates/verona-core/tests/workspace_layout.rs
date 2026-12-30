//! Checks the workspace layout rules from `AGENTS.md`.
//!
//! These tests read `cargo metadata` for the whole workspace, so they guard
//! every crate, not just `verona-core`:
//!
//! - Leaf crates never depend on `verona-core`.
//! - `verona-log` stays below providers, telemetry and core, even through
//!   optional and target-specific workspace dependencies.
//! - The logging backend declarations feed the shared R9.dependency baseline.
//!   No resolved `tracing` package enables the reverse bridge to `log`.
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
//!   `CLAUDE.md` that holds only `@AGENTS.md`. Each root index links to
//!   the corresponding crate files exactly once, including any glossary.
//! - A lint exception is an `expect` attribute, never `allow`. Clippy's
//!   `allow_attributes` checks only outer attributes in code it compiles,
//!   and CI runs clippy only on Unix, so it never sees an item under
//!   `cfg(windows)` or `cfg(not(unix))`. A test here scans the source for
//!   every form: inner attributes, `cfg_attr`, and outer attributes. It
//!   accepts an outer `allow` only beside
//!   `#[expect(clippy::allow_attributes)]` on the same item, for a file
//!   compiled into several crates.

#![cfg(test)]

#[path = "workspace_layout/metadata.rs"]
mod metadata;

use metadata::{dependencies, metadata, name, packages};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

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
/// I/O, and none is in the workspace. `secrecy` zeroes credential storage
/// on drop. `proptest`, `serde_json` and `toml` are dev-dependencies, for the
/// property tests and the round-trip tests.
const TYPES_ALLOWED: &[&str] = &[
    "blake3",
    "proptest",
    "secrecy",
    "serde",
    "serde_json",
    "thiserror",
    "toml",
    "url",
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
/// A crate's `AGENTS.md` stays under this size, so that the root file and a
/// crate's file fit well inside the 32 KiB that Codex and Verona load.
const AGENT_NOTES_MAX_BYTES: u64 = 3 * 1024;

fn dep_names(pkg: &Value) -> BTreeSet<&str> {
    dependencies(pkg)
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
    Path::new(&verona_testkit::package_path!("."))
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
        dirs.len() >= 41,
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

/// Walk declarations so that an inactive target or feature cannot hide an edge.
/// Cargo records a renamed dependency's package in `name` and its alias in `rename`.
fn forbidden_log_dependency(meta: &Value) -> Option<(&str, &str)> {
    const LOG: &str = "verona-log";
    let mut pending = vec![package(meta, LOG)];
    let mut seen = BTreeSet::new();
    while let Some(pkg) = pending.pop() {
        let parent = name(pkg);
        if !seen.insert(parent) {
            continue;
        }
        for dep in dependencies(pkg) {
            // Check the facade's direct dev-dependencies too. A test harness's
            // own dependencies stay out of the production graph.
            let dev = dep["kind"] == "dev";
            if dev && parent != LOG {
                continue;
            }
            let child = name(dep);
            if matches!(
                child,
                "verona-core" | "verona-telemetry" | "verona-provider"
            ) || child.starts_with("verona-provider-")
            {
                return Some((parent, child));
            }
            if !dev && let Some(member) = packages(meta).iter().find(|p| name(p) == child) {
                pending.push(member);
            }
        }
    }
    None
}

#[test]
fn logging_stays_below_providers_telemetry_and_core() {
    let meta = metadata();
    if let Some((parent, child)) = forbidden_log_dependency(&meta) {
        panic!("forbidden dependency of verona-log: {parent} depends on {child}");
    }
}

#[test]
fn logging_checks_package_names_and_only_follows_production_edges() {
    let graph = |target: &str, kind: Option<&str>| {
        serde_json::json!({"packages": [
            {"name": "verona-log", "dependencies": [{
                "name": target, "rename": "helper", "kind": kind,
                "target": "cfg(windows)", "optional": kind != Some("dev")
            }]},
            {"name": "fixture", "dependencies": [{"name": "verona-provider", "kind": "build"}]},
            {"name": "leaf", "dependencies": [
                {"name": "verona-telemetry", "kind": "dev"}, {"name": "verona-types"}
            ]}
        ]})
    };
    for target in ["verona-provider-compat", "verona-telemetry", "verona-core"] {
        for kind in [None, Some("build"), Some("dev")] {
            assert_eq!(
                forbidden_log_dependency(&graph(target, kind)),
                Some(("verona-log", target))
            );
        }
    }
    assert_eq!(
        forbidden_log_dependency(&graph("fixture", None)),
        Some(("fixture", "verona-provider"))
    );
    assert_eq!(
        forbidden_log_dependency(&graph("fixture", Some("dev"))),
        None
    );
    assert_eq!(forbidden_log_dependency(&graph("leaf", None)), None);
}

/// Cargo resolves the lock with all workspace features and platforms.
/// Both tracing/log and tracing/log-always add a direct dependency on log.
/// Reading that edge also catches transitive activations without asking
/// offline Cargo to download dependencies for other platforms.
fn reverse_log_bridge(lock: &toml::Table) -> bool {
    lock["package"].as_array().unwrap().iter().any(|pkg| {
        pkg["name"].as_str() == Some("tracing")
            && pkg.get("dependencies").is_some_and(|deps| {
                deps.as_array().unwrap().iter().any(|dep| {
                    // Multiple versions add the version and sometimes source.
                    dep.as_str().unwrap().split_whitespace().next() == Some("log")
                })
            })
    })
}

#[test]
fn logging_bridges_only_from_log_to_tracing() {
    for dir in metadata::projects(&workspace_root()) {
        let path = dir.join("Cargo.lock");
        let text = std::fs::read_to_string(&path).expect("read the project's lockfile");
        assert!(
            !reverse_log_bridge(&text.parse().expect("Cargo.lock parses")),
            "{}: remove tracing/log or tracing/log-always. Inspect cargo tree \
             --workspace --all-features --target all -e features -i tracing",
            path.display()
        );
    }
}

#[test]
fn reverse_bridge_check_reads_the_parent_and_exact_dependency_name() {
    for (parent, child, reverse) in [
        ("tracing", "log", true),
        ("tracing", "log 0.4.35", true),
        ("tracing", "log 0.4.35 (registry+file:///test)", true),
        ("tracing-log", "log", false),
        ("tracing", "log-helper", false),
    ] {
        let lock = format!(
            "[[package]]\nname = 'tracing'\n[[package]]\nname = '{parent}'\ndependencies = ['{child}']"
        );
        assert_eq!(reverse_log_bridge(&lock.parse().unwrap()), reverse);
    }
}

#[test]
fn each_logging_dependency_key_names_one_declaration() {
    let edges = metadata::backend_edges();
    let mut seen = BTreeSet::new();
    for edge in &edges {
        assert!(seen.insert(edge), "duplicate R9.dependency key {edge:?}");
    }
}

#[test]
fn logging_keys_use_cargo_packages_even_under_renames_and_inactive_features() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("lib.rs"), "").unwrap();
    std::fs::write(temp.path().join("Cargo.toml"), r#"
        [workspace]
        [package]
        name = "consumer"
        version = "0.0.0"
        edition = "2024"
        [lib]
        path = "lib.rs"
        [dependencies]
        tracing = { package = "serde", version = "1" }
        checked = { package = "verona-log", version = "1" }
        helpers = { package = "verona-log-macros", version = "1" }
        [target.'cfg(windows)'.dependencies]
        raw = { package = "tracing", version = "0.1", optional = true, default-features = false }
        [build-dependencies]
        export = { package = "opentelemetry_sdk", version = "0.33", features = ["trace", "testing"] }
        [dev-dependencies]
        capture = { package = "tracing-core", version = "0.1" }
        [features]
        bridge = ["raw?/log-always"]
    "#).unwrap();
    let meta = metadata::metadata_at(temp.path());
    let root = Path::new(meta["workspace_root"].as_str().unwrap());
    let mut edges = metadata::edges_in(root, &meta);
    edges.sort();
    assert_eq!(
        edges,
        [
            "opentelemetry_sdk build default as export testing,trace",
            r#"tracing normal no-default as raw optional target "cfg(windows)" bridge?=>log-always"#,
            "tracing-core dev default as capture",
            "verona-log-macros normal default as helpers",
        ]
        .map(|key| ("Cargo.toml".to_owned(), key.to_owned()))
    );
}

#[test]
fn changing_one_permission_changes_the_logging_dependency_key() {
    use serde_json::json;

    let original = json!({
        "name": "tracing", "kind": null, "rename": null, "target": null,
        "optional": false, "uses_default_features": true, "features": []
    });
    let edges = |deps: Vec<Value>| {
        let meta = json!({"packages": [{
            "manifest_path": "member/Cargo.toml", "features": {}, "dependencies": deps
        }]});
        metadata::edges_in(Path::new("member"), &meta)
    };
    let before = edges(vec![original.clone()]);
    assert_eq!(
        before,
        [("Cargo.toml".into(), "tracing normal default".into())]
    );
    for (field, replacement) in [
        ("name", json!("tracing-log")),
        ("name", json!("log")),
        ("name", json!("opentelemetry-otlp")),
        ("kind", json!("dev")),
        ("kind", json!("build")),
        ("rename", json!("backend")),
        ("target", json!("cfg(unix)")),
        ("optional", json!(true)),
        ("uses_default_features", json!(false)),
        ("features", json!(["max_level_off"])),
    ] {
        let mut changed = original.clone();
        changed[field] = replacement;
        let after = edges(vec![changed]);
        assert_eq!(after.len(), before.len());
        assert_ne!(after, before, "{field}");
    }
    assert_eq!(edges(vec![original.clone(), original]).len(), 2);
    assert_eq!(edges(Vec::new()), Vec::<(String, String)>::new());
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

/// Every `.rs` file under `dir`, skipping build output and hidden
/// directories.
fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("source dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let kind = entry.file_type().expect("file type");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rust_sources(&path, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

const fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `src` with comments and the contents of string and character literals
/// replaced by spaces, keeping line breaks so that line numbers still match.
fn code_only(src: &str) -> Vec<char> {
    let mut chars: Vec<char> = src.chars().collect();
    let blank = |chars: &mut [char], from: usize, to: usize| {
        let to = to.min(chars.len());
        for c in &mut chars[from..to] {
            if *c != '\n' {
                *c = ' ';
            }
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let next = chars.get(i + 1).copied();
        match chars[i] {
            '/' if next == Some('/') => {
                let end = chars[i..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map_or(chars.len(), |n| i + n);
                blank(&mut chars, i, end);
                i = end;
            }
            '/' if next == Some('*') => {
                let (mut j, mut depth) = (i + 2, 1);
                while j < chars.len() && depth > 0 {
                    match (chars[j], chars.get(j + 1)) {
                        ('/', Some('*')) => (depth, j) = (depth + 1, j + 2),
                        ('*', Some('/')) => (depth, j) = (depth - 1, j + 2),
                        _ => j += 1,
                    }
                }
                blank(&mut chars, i, j);
                i = j;
            }
            '"' => {
                // A raw string is `r`, any number of `#`, then the quote,
                // optionally after a `b` or `c` prefix.
                let hashes = chars[..i].iter().rev().take_while(|&&c| c == '#').count();
                let r = i - hashes;
                let prefix_start = if r >= 2 && matches!(chars[r - 2], 'b' | 'c') {
                    r - 2
                } else {
                    r.saturating_sub(1)
                };
                let raw = r >= 1
                    && chars[r - 1] == 'r'
                    && (prefix_start == 0 || !is_ident_char(chars[prefix_start - 1]));
                let mut j = i + 1;
                if raw {
                    while j < chars.len()
                        && !(chars[j] == '"'
                            && chars[j + 1..].iter().take_while(|&&c| c == '#').count() >= hashes)
                    {
                        j += 1;
                    }
                    j += 1 + hashes;
                } else {
                    while j < chars.len() && chars[j] != '"' {
                        j += if chars[j] == '\\' { 2 } else { 1 };
                    }
                    j += 1;
                }
                blank(&mut chars, i + 1, j.saturating_sub(1));
                i = j;
            }
            '\'' => {
                // A character literal, as opposed to a lifetime or a label.
                let end = if next == Some('\\') {
                    chars[i + 2..]
                        .iter()
                        .skip(1)
                        .position(|&c| c == '\'')
                        .map(|n| i + 3 + n)
                } else if chars.get(i + 2) == Some(&'\'') {
                    Some(i + 2)
                } else {
                    None
                };
                if let Some(end) = end {
                    blank(&mut chars, i + 1, end);
                    i = end + 1;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    chars
}

/// The tokens of `code`: identifiers and single punctuation characters, each
/// with its 1-based line.
fn tokens(code: &[char]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let (mut line, mut i) = (1, 0);
    while i < code.len() {
        let c = code[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if is_ident_char(c) {
            let len = code[i..].iter().take_while(|&&c| is_ident_char(c)).count();
            out.push((line, code[i..i + len].iter().collect()));
            i += len;
        } else {
            out.push((line, c.to_string()));
            i += 1;
        }
    }
    out
}

/// The index of the token that closes the bracket opened at `open`, or the
/// number of tokens if it is never closed.
fn group_end(tokens: &[(usize, String)], open: usize) -> usize {
    let mut depth = 0;
    for (i, (_, token)) in tokens.iter().enumerate().skip(open) {
        match token.as_str() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Lint suppressions written as `allow`, which clippy does not always
/// report. Each finding is a 1-based line and what was found there.
///
/// `clippy::allow_attributes` does not check an inner `allow` attribute, or
/// an `allow` inside `cfg_attr`, whose condition may be false on the
/// platform clippy runs on. It checks an outer `allow` attribute only in
/// code that clippy compiles, and CI runs clippy only on Unix, so it never
/// sees one on an item under `cfg(windows)` or `cfg(not(unix))`. The scan
/// reports all three forms. It accepts an outer `allow` when the same
/// attribute list, before or after it, holds
/// `#[expect(clippy::allow_attributes, ..)]`. That is how a file compiled
/// into several crates keeps an `allow` for a lint that fires in only some
/// of them.
fn unreported_allows(src: &str) -> Vec<(usize, &'static str)> {
    let tokens = tokens(&code_only(src));
    let text = |i: usize| tokens.get(i).map(|(_, t)| t.as_str());
    let mut found = Vec::new();
    for (i, (line, token)) in tokens.iter().enumerate() {
        if token == "#"
            && text(i + 1) == Some("!")
            && text(i + 2) == Some("[")
            && text(i + 3) == Some("allow")
        {
            found.push((*line, "inner allow attribute"));
        }
        if token == "cfg_attr" && text(i + 1) == Some("(") {
            for pair in tokens[i + 2..group_end(&tokens, i + 1)].windows(2) {
                if pair[0].1 == "allow" && pair[1].1 == "(" {
                    found.push((pair[0].0, "allow inside cfg_attr"));
                }
            }
        }
    }

    // A run of outer attributes, `#[..]` after `#[..]`, is the attribute
    // list of one item. Comments between them, doc comments included, are
    // already blank.
    let exception = ["clippy", ":", ":", "allow_attributes"];
    let mut i = 0;
    while i < tokens.len() {
        let mut list = Vec::new();
        while text(i) == Some("#") && text(i + 1) == Some("[") {
            let end = group_end(&tokens, i + 1);
            list.push(i..end);
            i = end + 1;
        }
        let excepted = list.iter().any(|attr| {
            text(attr.start + 2) == Some("expect")
                && tokens[attr.clone()]
                    .windows(exception.len())
                    .any(|path| path.iter().map(|(_, t)| t.as_str()).eq(exception))
        });
        for attr in &list {
            if text(attr.start + 2) == Some("allow") && !excepted {
                found.push((tokens[attr.start].0, "outer allow attribute"));
            }
        }
        if list.is_empty() {
            i += 1;
        }
    }
    found.sort_by_key(|&(line, _)| line);
    found
}

#[test]
fn lint_exceptions_are_expectations() {
    // The scan finds all three forms, skips comments and literals, and
    // accepts an outer allow beside a shared-fixture expect on its item.
    let sample = r##"
        //! A crate.
        #![allow(dead_code)]
        mod m {
            #![ allow (unused)]
        }
        #[cfg_attr(windows, expect(clippy::allow_attributes), allow(dead_code))]
        // #![allow(dead_code)] #[cfg_attr(windows, allow(dead_code))]
        /* #![allow(dead_code)] /* nested */ #![allow(dead_code)] */
        const S: &str = "#![allow(dead_code)]";
        const R: &str = r#"#![allow(dead_code)] "quoted" "#;
        const Q: char = '"';
        fn f<'a>(_: &'a str) -> char { '\'' }
        #[cfg_attr(all(), expect(dead_code, reason = "allow(x)"))]
        #[expect(clippy::allow_attributes, reason = "shared fixture")]
        #[allow(dead_code)]
        #![cfg_attr(windows, allow(unused))]
        /// Clippy never compiles this.
        #[cfg(windows)]
        # [ allow (clippy::unnecessary_wraps)]
        fn sync_dir() -> Result<(), ()> { Ok(()) }
        #[allow(dead_code)]
        // The exception may come after the allow.
        #[expect(clippy::allow_attributes, reason = "shared fixture")]
        mod harness;
        #[expect(dead_code, reason = "names another lint")]
        #[allow(unused)]
        mod other;
    "##;
    assert_eq!(
        unreported_allows(sample),
        [
            (3, "inner allow attribute"),
            (5, "inner allow attribute"),
            (7, "allow inside cfg_attr"),
            (17, "allow inside cfg_attr"),
            (20, "outer allow attribute"),
            (27, "outer allow attribute"),
        ]
    );

    let root = workspace_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    assert!(files.len() > 100, "found only {} source files", files.len());
    let mut found = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file).expect("read source file");
        for (line, what) in unreported_allows(&src) {
            let path = file.strip_prefix(&root).expect("under the workspace");
            found.push(format!("{}:{line}: {what}", path.display()));
        }
    }
    assert!(
        found.is_empty(),
        "write #[expect(lint, reason = \"...\")] on the smallest enclosing item instead. \
         This test checks outer #[allow] attributes too, because CI runs clippy only on \
         Unix and clippy's allow_attributes never sees an item under cfg(windows) or \
         cfg(not(unix)). A file compiled into several crates may keep an #[allow] with \
         #[expect(clippy::allow_attributes, reason = \"...\")] on the same item:\n{}",
        found.join("\n")
    );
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
        .flat_map(dependencies)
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
        for dep in dependencies(pkg) {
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

/// Check the first cell of each crate-map row or the leading link of each
/// list item (#1037). Links in prose, including the rest of a row, are not
/// index entries. The caller supplies only crates with the applicable file.
fn check_index(
    text: &str,
    heading: &str,
    file: &str,
    mut missing: BTreeSet<&str>,
) -> Result<(), String> {
    let mut in_index = false;
    let mut found = false;
    for line in text.lines().map(str::trim) {
        if line == heading {
            if found {
                return Err(format!("duplicate heading {heading}"));
            }
            found = true;
            in_index = true;
        } else if line.starts_with("## ") || line.starts_with("# ") {
            in_index = false;
        }
        if !in_index {
            continue;
        }
        let Some(entry) = line.strip_prefix('|').or_else(|| {
            line.strip_prefix(['-', '*', '+'])
                .filter(|rest| rest.starts_with(char::is_whitespace))
        }) else {
            continue;
        };
        let Some(link) = entry.trim_start().strip_prefix('[') else {
            continue;
        };
        let broken = || format!("broken crate link in {line}");
        let (label, rest) = link.split_once("](").ok_or_else(broken)?;
        let (target, _) = rest.split_once(')').ok_or_else(broken)?;
        let member = label.trim_matches('`');
        if !missing.remove(member) {
            return Err(format!("duplicate or unexpected entry for {member}"));
        }
        let expected = format!("crates/{member}/{file}");
        if target != expected {
            return Err(format!("{member} links to {target}, expected {expected}"));
        }
    }
    if !found {
        return Err(format!("missing {heading}"));
    }
    if !missing.is_empty() {
        return Err(format!("add links to {file} for {missing:?}"));
    }
    Ok(())
}

#[test]
fn crate_indexes_link_to_the_workspace_files() {
    let meta = metadata();
    for (file, heading) in [
        ("AGENTS.md", "## Crate map"),
        ("REVIEW.md", "## Crate review notes"),
        ("GLOSSARY.md", "## Crate glossaries"),
    ] {
        let members = packages(&meta)
            .iter()
            .filter(|pkg| crate_dir(pkg).join(file).is_file())
            .map(name)
            .collect();
        let text = std::fs::read_to_string(workspace_root().join(file)).expect("read root index");
        check_index(&text, heading, file, members)
            .unwrap_or_else(|error| panic!("{file} {heading}: {error}"));
    }
}

#[test]
fn crate_index_checks_only_entries_in_the_named_section() {
    let heading = "## Crate review notes";
    let link = "[`verona-one`](crates/verona-one/REVIEW.md)";
    let check = |rows: &str| {
        let text = format!("- {link}\n{heading}\nSee {link}.\n{rows}\n## More\n- {link}");
        check_index(&text, heading, "REVIEW.md", BTreeSet::from(["verona-one"]))
    };
    assert_eq!(check(&format!("- {link}: see {link}.")), Ok(()));
    assert_eq!(check(&format!("| {link} | See {link}. |")), Ok(()));
    for (rows, cause) in [
        (String::new(), "add links"),
        (format!("- {link}\n* {link}"), "duplicate"),
        (format!("- {link}\n+ {link}"), "duplicate"),
        (format!("|{link}|\n|  {link} |"), "duplicate"),
        (format!("- {link}\n{heading}"), "duplicate heading"),
        (
            format!("- {}", link.trim_end_matches(')')),
            "broken crate link",
        ),
        (
            format!("- {link}").replace("REVIEW", "AGENTS"),
            "expected crates/verona-one/REVIEW.md",
        ),
        (
            format!("- {link}\n- [`gone`](crates/gone/REVIEW.md)"),
            "gone",
        ),
    ] {
        let error = check(&rows).expect_err("bad index");
        assert!(error.contains(cause), "{error}");
    }

    // A crate without a glossary needs no link. A link to the absent file
    // is a broken target even when the crate itself exists.
    let glossary = "## Crate glossaries";
    assert_eq!(
        check_index(glossary, glossary, "GLOSSARY.md", BTreeSet::new()),
        Ok(())
    );
    let stale = format!("{glossary}\n- [`verona-one`](crates/verona-one/GLOSSARY.md)");
    assert!(
        check_index(&stale, glossary, "GLOSSARY.md", BTreeSet::new())
            .expect_err("missing optional file")
            .contains("verona-one")
    );
}
