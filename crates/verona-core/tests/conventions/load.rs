//! Loading and R0 (#726): find every Rust file under `crates/`, parse it,
//! and walk each crate's module tree from its roots.
//!
//! - `R0.parse`: every `.rs` file under `crates/` parses with `syn`.
//! - `R0.mod`: every `mod name;` declaration has a file. The walk follows
//!   `#[path]` attributes, including ones that point into another crate's
//!   directory, such as `crates/verona-cli/src/decision_import.rs`.
//! - `R0.unreached`: a crate root reaches every file. The roots are
//!   `src/lib.rs`, `src/main.rs` and `build.rs`; each `.rs` file in
//!   `src/bin`, `tests/`, `benches/` and `examples/`, and each `main.rs` one
//!   directory below them; and the paths of the `[lib]`, `[[bin]]`,
//!   `[[test]]`, `[[bench]]` and `[[example]]` targets in the crate's
//!   manifest.
//! - `R0.project`: [`OUTSIDE_WORKSPACE`] names every separate Cargo project
//!   under `crates/`, and every directory on it and on [`SOURCE_DATA`]
//!   exists. Their files are not scanned, so a new nested project fails
//!   R0 until it is added to the list. The literals of those that ship
//!   ([`Facts::separate_literals`]) are the exception.
//!
//! A file that only test roots (`tests/`, `benches/`, `examples/`, and the
//! `[[test]]`, `[[bench]]` and `[[example]]` targets) reach, or only through
//! a `#[cfg(test)]` module, is test code. A file reached both ways is
//! production code. A file belongs to the crate whose directory holds it.
//!
//! The load also reads which workspace crates each crate depends on from its
//! manifest ([`Facts::deps`]), for R1 (#727).
//!
//! R0 has no baseline: every finding fails.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::rules::Finding;
use crate::scan::{self, Facts, Literal, ModDecl, Source};

pub(crate) use crate::metadata::OUTSIDE_WORKSPACE;

/// Directories of Rust files that tests read as text. Not scanned.
pub(crate) const SOURCE_DATA: &[(&str, &str)] = &[(
    "crates/verona-syntax/tests/fixtures/",
    "sources that the outline tests read with include_str!",
)];

/// The scanned workspace.
#[derive(Debug, Default)]
pub(crate) struct Workspace {
    pub(crate) files: usize,
    pub(crate) lines: usize,
    /// The R0 findings.
    pub(crate) problems: Vec<Finding>,
    pub(crate) facts: Facts,
}

/// What one file contributes before the walk knows whether it is test
/// code.
#[derive(Debug, Default)]
struct Parsed {
    lines: usize,
    mods: Vec<ModDecl>,
    facts: Facts,
    error: Option<(usize, String)>,
}

/// The workspace root.
pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .canonicalize()
        .expect("canonical workspace root")
}

/// `path` from the workspace root, with `/` separators.
fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The crate whose directory holds a file.
fn crate_of(rel: &str) -> &str {
    rel.strip_prefix("crates/")
        .and_then(|r| r.split('/').next())
        .unwrap_or("")
}

fn is_rust(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "rs")
}

fn problem(rule: &'static str, path: String, line: usize, key: &str, message: String) -> Finding {
    let hint = match rule {
        "R0.parse" => "syn cannot read this; if rustc can, update syn in [workspace.dependencies]",
        "R0.mod" => "add the module's file, or fix the `mod` declaration or its #[path]",
        "R0.unreached" => {
            "declare the module with `mod`, delete the file, or list its directory in \
             OUTSIDE_WORKSPACE or SOURCE_DATA (tests/conventions/load.rs) with a reason"
        }
        _ => "list the project in OUTSIDE_WORKSPACE (tests/conventions/load.rs) with a reason",
    };
    Finding {
        rule,
        subject: path.clone(),
        path,
        line,
        test: false,
        key: key.to_owned(),
        message,
        hint: hint.to_owned(),
        allowed: None,
    }
}

fn unparsed(path: String, line: usize, error: &str) -> Finding {
    let message = format!("syn cannot parse it: {error}");
    problem("R0.parse", path, line, "parse", message)
}

fn skipped(rel: &str) -> bool {
    OUTSIDE_WORKSPACE
        .iter()
        .chain(SOURCE_DATA)
        .any(|(dir, _)| rel.starts_with(dir))
}

/// Every Rust file under `dir`, outside skipped directories, and each
/// nested manifest that [`OUTSIDE_WORKSPACE`] does not list.
fn find_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    files: &mut Vec<PathBuf>,
    out: &mut Vec<Finding>,
) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read a directory under crates/")
        .map(|e| e.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let rel = relative(root, &path);
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") || skipped(&format!("{rel}/")) {
                continue;
            }
            find_files(root, &path, depth + 1, files, out);
        } else if is_rust(&path) {
            files.push(path.canonicalize().expect("canonical source path"));
        } else if depth > 1 && path.file_name().is_some_and(|n| n == "Cargo.toml") {
            out.push(problem(
                "R0.project",
                rel,
                1,
                "Cargo.toml",
                "a separate Cargo project under crates/ is not on OUTSIDE_WORKSPACE".to_owned(),
            ));
        }
    }
}

/// The crate roots in a crate's directory, and whether each is test code.
fn crate_roots(dir: &Path) -> Vec<(PathBuf, bool)> {
    let mut roots = Vec::new();
    for file in ["src/lib.rs", "src/main.rs", "build.rs"] {
        if dir.join(file).is_file() {
            roots.push((dir.join(file), false));
        }
    }
    for (sub, test) in [
        ("src/bin", false),
        ("tests", true),
        ("benches", true),
        ("examples", true),
    ] {
        let Ok(entries) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for path in entries.map(|e| e.expect("directory entry").path()) {
            if path.is_file() && is_rust(&path) {
                roots.push((path, test));
            } else if path.join("main.rs").is_file() {
                roots.push((path.join("main.rs"), test));
            }
        }
    }
    let manifest: toml::Table = std::fs::read_to_string(dir.join("Cargo.toml"))
        .expect("read a crate manifest")
        .parse()
        .expect("crate manifest parses");
    if let Some(path) = manifest
        .get("lib")
        .and_then(|lib| lib.get("path"))
        .and_then(toml::Value::as_str)
    {
        roots.push((dir.join(path), false));
    }
    for (section, test) in [
        ("bin", false),
        ("test", true),
        ("bench", true),
        ("example", true),
    ] {
        let targets = manifest.get(section).and_then(toml::Value::as_array);
        for target in targets.into_iter().flatten() {
            if let Some(path) = target.get("path").and_then(toml::Value::as_str) {
                roots.push((dir.join(path), test));
            }
        }
    }
    roots
}

/// The workspace crates among `crates` that a crate's manifest names as
/// normal or build dependencies, target-specific ones included
/// ([`Facts::deps`]).
fn workspace_deps(dir: &Path, crates: &BTreeSet<String>) -> BTreeSet<String> {
    const SECTIONS: [&str; 2] = ["dependencies", "build-dependencies"];
    let manifest: toml::Table = std::fs::read_to_string(dir.join("Cargo.toml"))
        .expect("read a crate manifest")
        .parse()
        .expect("crate manifest parses");
    let mut tables: Vec<&toml::Table> = SECTIONS
        .iter()
        .filter_map(|s| manifest.get(*s).and_then(toml::Value::as_table))
        .collect();
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    for target in targets.into_iter().flat_map(|t| t.values()) {
        tables.extend(
            SECTIONS
                .iter()
                .filter_map(|s| target.get(*s).and_then(toml::Value::as_table)),
        );
    }
    tables
        .into_iter()
        .flatten()
        .map(|(key, value)| {
            value
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key)
                .to_owned()
        })
        .filter(|name| crates.contains(name))
        .collect()
}

/// Parses and scans one file.
fn parse(root: &Path, file: &Path) -> Parsed {
    let rel = relative(root, file);
    let text = std::fs::read_to_string(file).expect("read a source file");
    let mut parsed = Parsed {
        lines: text.lines().count(),
        ..Parsed::default()
    };
    match syn::parse_file(&text) {
        Ok(ast) => {
            parsed.mods = scan::mod_decls(&ast.items);
            let src = Source {
                krate: crate_of(&rel),
                path: &rel,
            };
            parsed.facts = scan::file(src, &ast);
        }
        Err(err) => parsed.error = Some((scan::line(err.span()), err.to_string())),
    }
    parsed
}

/// The literals in the sources of the separate projects that ship: those
/// that are not under a crate's `tests/`.
fn separate_literals(root: &Path, out: &mut Vec<Finding>) -> Vec<Literal> {
    let mut literals = Vec::new();
    let mut pending: Vec<PathBuf> = OUTSIDE_WORKSPACE
        .iter()
        .filter(|(dir, _)| !dir.contains("/tests/"))
        .map(|(dir, _)| root.join(dir).join("src"))
        .collect();
    while let Some(path) = pending.pop() {
        if is_rust(&path) {
            let parsed = parse(root, &path);
            literals.extend(parsed.facts.literals);
            if let Some((line, error)) = parsed.error {
                out.push(unparsed(relative(root, &path), line, &error));
            }
        } else if path.is_dir() {
            let entries = std::fs::read_dir(&path).expect("read a separate project's sources");
            pending.extend(entries.map(|e| e.expect("directory entry").path()));
        }
    }
    literals
}

/// Runs [`parse`] on every file, spread over the available cores. Syntax
/// trees cannot cross threads, so each worker parses and scans its own
/// files.
fn parse_all(root: &Path, files: &[PathBuf]) -> Vec<Parsed> {
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let mut results: Vec<Option<Parsed>> = files.iter().map(|_| None).collect();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(file) = files.get(i) else { break };
                        out.push((i, parse(root, file)));
                    }
                    out
                })
            })
            .collect();
        for handle in handles {
            for (i, parsed) in handle.join().expect("a parsing worker finishes") {
                results[i] = Some(parsed);
            }
        }
    });
    results
        .into_iter()
        .map(|r| r.expect("every file is parsed"))
        .collect()
}

/// Walks every crate's module tree from its roots. Returns whether each
/// reached file is test code.
fn walk(
    root: &Path,
    crate_dirs: &[PathBuf],
    files: &[PathBuf],
    parsed: &[Parsed],
    out: &mut Vec<Finding>,
) -> BTreeMap<usize, bool> {
    let index: BTreeMap<&Path, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.as_path(), i))
        .collect();
    let mut reached: BTreeMap<usize, bool> = BTreeMap::new();
    // Each entry is a module's file, the directory its own `mod`
    // declarations resolve in, and whether it is test code.
    let mut stack: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for dir in crate_dirs {
        for (file, test) in crate_roots(dir) {
            let module_dir = file
                .parent()
                .expect("a crate root has a parent")
                .to_path_buf();
            stack.push((file, module_dir, test));
        }
    }
    while let Some((file, module_dir, test)) = stack.pop() {
        let Some(&i) = file
            .canonicalize()
            .ok()
            .as_deref()
            .and_then(|f| index.get(f))
        else {
            // A missing `mod` file is reported where it is declared, and a
            // missing target where its manifest names it.
            let rel = relative(root, &file);
            if !skipped(&rel) {
                out.push(problem(
                    "R0.mod",
                    rel,
                    1,
                    "missing",
                    "a crate root or `#[path]` names a file that is not there".to_owned(),
                ));
            }
            continue;
        };
        if reached.get(&i).is_some_and(|&seen| seen <= test) {
            continue;
        }
        reached.insert(i, test);
        let file_dir = files[i].parent().expect("a source file has a parent");
        for decl in &parsed[i].mods {
            let dir = decl
                .inline
                .iter()
                .fold(module_dir.clone(), |d, m| d.join(m));
            let test = test || decl.test;
            let name = &decl.name;
            if let Some(path) = &decl.path {
                // Outside inline modules, `#[path]` is relative to the
                // file's directory; inside them, to the inline modules'.
                let base = if decl.inline.is_empty() {
                    file_dir
                } else {
                    &dir
                };
                let child = base.join(path);
                if child.is_file() {
                    let child_dir = child.parent().expect("a module has a parent").to_path_buf();
                    stack.push((child, child_dir, test));
                    continue;
                }
            } else if dir.join(format!("{name}.rs")).is_file() {
                stack.push((dir.join(format!("{name}.rs")), dir.join(name), test));
                continue;
            } else if dir.join(name).join("mod.rs").is_file() {
                stack.push((dir.join(name).join("mod.rs"), dir.join(name), test));
                continue;
            }
            out.push(problem(
                "R0.mod",
                relative(root, &files[i]),
                decl.line,
                &format!("mod {name}"),
                format!("cannot find the file for `mod {name}`"),
            ));
        }
    }
    reached
}

/// Parses the workspace and runs R0.
pub(crate) fn workspace() -> Workspace {
    let root = workspace_root();
    let crates = root.join("crates");
    let mut problems = Vec::new();
    for (dir, _) in OUTSIDE_WORKSPACE.iter().chain(SOURCE_DATA) {
        if !root.join(dir).is_dir() {
            problems.push(problem(
                "R0.project",
                (*dir).to_owned(),
                1,
                "listed",
                "a directory on OUTSIDE_WORKSPACE or SOURCE_DATA does not exist".to_owned(),
            ));
        }
    }
    let mut files = Vec::new();
    find_files(&root, &crates, 0, &mut files, &mut problems);
    files.sort();
    let parsed = parse_all(&root, &files);
    let mut crate_dirs: Vec<PathBuf> = std::fs::read_dir(&crates)
        .expect("read crates/")
        .map(|e| e.expect("directory entry").path())
        .filter(|p| p.join("Cargo.toml").is_file())
        .collect();
    crate_dirs.sort();
    let reached = walk(&root, &crate_dirs, &files, &parsed, &mut problems);
    let mut workspace = Workspace::default();
    for (i, (file, parsed)) in files.iter().zip(parsed).enumerate() {
        let rel = relative(&root, file);
        if let Some((line, error)) = parsed.error {
            problems.push(unparsed(rel, line, &error));
            continue;
        }
        let Some(&test) = reached.get(&i) else {
            problems.push(problem(
                "R0.unreached",
                rel,
                1,
                "unreached",
                "no crate root reaches this file".to_owned(),
            ));
            continue;
        };
        workspace.files += 1;
        workspace.lines += parsed.lines;
        workspace.facts.extend(parsed.facts, test);
    }
    workspace.facts.resolve();
    workspace.facts.logging_dependencies = crate::metadata::backend_edges();
    workspace.facts.separate_literals = separate_literals(&root, &mut problems);
    let names: BTreeSet<String> = crate_dirs
        .iter()
        .map(|dir| relative(&crates, dir))
        .collect();
    for dir in &crate_dirs {
        let deps = workspace_deps(dir, &names);
        workspace.facts.deps.insert(relative(&crates, dir), deps);
    }
    problems.sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
    workspace.problems = problems;
    workspace
}
