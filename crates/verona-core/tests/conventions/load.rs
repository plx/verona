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
//! The names that a file uses ([`Facts::names`]) belong instead to each crate
//! whose roots reach it, because that crate's dependencies are the ones it
//! can name (#911).
//!
//! The load also reads which workspace crates each crate depends on from its
//! manifest ([`Facts::deps`]), for R1 (#727), and every dependency that a
//! manifest declares ([`Facts::dependencies`]), for R12.
//!
//! R0 has no baseline: every finding fails.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::rules::{Finding, r12};
use crate::scan::names::{self, Area, FileNames};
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
    names: FileNames,
    error: Option<(usize, String)>,
}

/// The workspace root.
pub(crate) fn workspace_root() -> PathBuf {
    Path::new(&verona_testkit::package_path!("."))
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

/// The crate roots in a crate's directory, and the area each belongs to.
fn crate_roots(dir: &Path) -> Vec<(PathBuf, Area)> {
    let mut roots = Vec::new();
    for (file, area) in [
        ("src/lib.rs", Area::Production),
        ("src/main.rs", Area::Production),
        ("build.rs", Area::Build),
    ] {
        if dir.join(file).is_file() {
            roots.push((dir.join(file), area));
        }
    }
    for (sub, area) in [
        ("src/bin", Area::Production),
        ("tests", Area::Test),
        ("benches", Area::Test),
        ("examples", Area::Test),
    ] {
        let Ok(entries) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for path in entries.map(|e| e.expect("directory entry").path()) {
            if path.is_file() && is_rust(&path) {
                roots.push((path, area));
            } else if path.join("main.rs").is_file() {
                roots.push((path.join("main.rs"), area));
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
        roots.push((dir.join(path), Area::Production));
    }
    for (section, area) in [
        ("bin", Area::Production),
        ("test", Area::Test),
        ("bench", Area::Test),
        ("example", Area::Test),
    ] {
        let targets = manifest.get(section).and_then(toml::Value::as_array);
        for target in targets.into_iter().flatten() {
            if let Some(path) = target.get("path").and_then(toml::Value::as_str) {
                roots.push((dir.join(path), area));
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
            parsed.facts = scan::file(src, &text, &ast);
            parsed.names = names::file(&ast);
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

/// The crates that compile a file, by directory name, and the area each
/// reaches it in. One crate can reach a file in two areas.
type Reach = BTreeSet<(String, Area)>;

/// A file that the walk has yet to visit.
struct Module {
    file: PathBuf,
    /// The directory that the file's own `mod` declarations resolve in.
    dir: PathBuf,
    krate: String,
    area: Area,
}

/// Walks every crate's module tree from its roots, and returns what reaches
/// each file.
fn walk(
    root: &Path,
    crate_dirs: &[PathBuf],
    files: &[PathBuf],
    parsed: &[Parsed],
    out: &mut Vec<Finding>,
) -> BTreeMap<usize, Reach> {
    let index: BTreeMap<&Path, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.as_path(), i))
        .collect();
    let mut reached: BTreeMap<usize, Reach> = BTreeMap::new();
    let mut stack: Vec<Module> = Vec::new();
    for dir in crate_dirs {
        for (file, area) in crate_roots(dir) {
            let module_dir = file
                .parent()
                .expect("a crate root has a parent")
                .to_path_buf();
            stack.push(Module {
                file,
                dir: module_dir,
                krate: crate_of(&relative(root, dir)).to_owned(),
                area,
            });
        }
    }
    while let Some(module) = stack.pop() {
        let Module {
            file,
            dir: module_dir,
            krate,
            area,
        } = module;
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
        if !reached.entry(i).or_default().insert((krate.clone(), area)) {
            continue;
        }
        let file_dir = files[i].parent().expect("a source file has a parent");
        for decl in &parsed[i].mods {
            let dir = decl
                .inline
                .iter()
                .fold(module_dir.clone(), |d, m| d.join(m));
            let area = if decl.test { Area::Test } else { area };
            let mut push = |file: PathBuf, dir: PathBuf| {
                stack.push(Module {
                    file,
                    dir,
                    krate: krate.clone(),
                    area,
                });
            };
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
                    push(child, child_dir);
                    continue;
                }
            } else if dir.join(format!("{name}.rs")).is_file() {
                push(dir.join(format!("{name}.rs")), dir.join(name));
                continue;
            } else if dir.join(name).join("mod.rs").is_file() {
                push(dir.join(name).join("mod.rs"), dir.join(name));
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
        let Some(reach) = reached.get(&i) else {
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
        for (krate, area) in reach {
            workspace.facts.names.add(krate, *area, &parsed.names);
        }
        let test = reach.iter().all(|(_, area)| *area == Area::Test);
        workspace.facts.extend(parsed.facts, test);
    }
    workspace.facts.resolve();
    workspace.facts.logging_dependencies = crate::metadata::backend_edges();
    workspace.facts.dependencies = r12::declared(&crate::metadata::metadata());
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

#[cfg(test)]
mod tests {
    use super::{Area, Facts, parse_all, walk};

    /// The names of a file count for the crates that compile it, not for the
    /// one whose directory holds it (#911).
    #[test]
    fn a_file_counts_for_each_crate_and_area_that_reaches_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for (path, text) in [
            ("crates/a/Cargo.toml", ""),
            ("crates/a/src/lib.rs", "mod used; #[cfg(test)] mod checks;"),
            ("crates/a/src/used.rs", "use in_used::X;"),
            ("crates/a/src/checks.rs", "use in_checks::X;"),
            ("crates/a/build.rs", "#[path = \"src/used.rs\"] mod used;"),
            ("crates/a/shared/mod.rs", "mod inner;"),
            ("crates/a/shared/inner.rs", "use in_shared::X;"),
            (
                "crates/b/Cargo.toml",
                "[[test]]\nname = 't'\npath = '../a/shared/mod.rs'",
            ),
            (
                "crates/b/src/main.rs",
                "#[path = \"../../a/shared/mod.rs\"] mod shared;",
            ),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let crates = ["a", "b"].map(|name| root.join("crates").join(name));
        let mut files = Vec::new();
        let mut problems = Vec::new();
        super::find_files(&root, &root.join("crates"), 0, &mut files, &mut problems);
        let parsed = parse_all(&root, &files);
        let reached = walk(&root, &crates, &files, &parsed, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");

        let mut facts = Facts::default();
        for (i, reach) in &reached {
            for (krate, area) in reach {
                facts.names.add(krate, *area, &parsed[*i].names);
            }
        }
        let areas = |krate, name| {
            [Area::Build, Area::Production, Area::Test]
                .into_iter()
                .filter(|area| facts.names.has(krate, name, *area))
                .collect::<Vec<_>>()
        };
        assert_eq!(areas("a", "in_used"), [Area::Build, Area::Production]);
        assert_eq!(areas("a", "in_checks"), [Area::Test]);
        assert_eq!(areas("a", "in_shared"), []);
        assert_eq!(areas("b", "in_shared"), [Area::Production, Area::Test]);
    }
}
