//! R12 (#911): a crate's code names every dependency in its manifest.
//!
//! `R12.unnamed` reports each entry of a crate's dependency sections that the
//! code it serves does not name:
//!
//! - `[dependencies]`: the library and the binaries, without test code;
//! - `[build-dependencies]`: `build.rs` and its modules;
//! - `[dev-dependencies]`: anything but `build.rs`.
//!
//! Cargo's `unused_dependencies` lint finds only some of these. Rustc counts
//! a dependency as used when another dependency of the same target depends on
//! it, and Cargo never checks `[dev-dependencies]`.
//!
//! [`names`](crate::scan::names) says what naming a crate means. A file counts
//! for each crate that compiles it, wherever the file is. The code
//! names an entry by its alias, or else by its package, with `_` for `-`.
//!
//! The subject is the manifest, and the key is the package, the section's kind
//! (`normal`, `build` or `dev`), and the alias and target if the entry has
//! them. An entry that a crate needs without naming it, for example to turn on
//! a feature of a crate deeper in the graph, goes in [`crate::ALLOWED`]. That
//! entry fails once the code names the dependency or the manifest drops it.
//!
//! # Limits
//!
//! - Code under any `cfg` counts, so an optional dependency needs no
//!   exception. An entry in a `[target]` table counts as named wherever the
//!   code names it. The rule does not compare the two `cfg`s, because a `mod`
//!   in another file can hold the code's. Code that names a crate outside the
//!   entry's target does not compile there. What the rule misses is a crate
//!   declared for two targets and named under one of them.
//! - Any path that starts with the name counts, so a module or an import of
//!   the same name can hide an unused entry.
//! - `#[cfg(test)]` inside a function counts as test code on an item, a
//!   `let`, a match arm, a struct's field and a statement that is a block, an
//!   `if`, or a macro, function or method call. It does not count on another
//!   expression, on a parameter or inside a macro's arguments.
//! - The separate projects under `crates/` are not members, so the rule does
//!   not read their manifests.
//! - A path in a string, as in `#[serde(with = "..")]`, and a doctest do not
//!   count.
//! - A library whose name differs from its package's needs an exception. No
//!   dependency has one today. `cargo metadata` knows the name only when it
//!   resolves the graph, which needs the manifests of every platform's
//!   dependencies, and an offline checkout may not have them.

use std::path::Path;

use serde_json::Value;

use crate::metadata;
use crate::rules::Finding;
use crate::scan::Facts;
use crate::scan::names::Area;

/// One entry of a dependency section.
#[derive(Debug)]
pub(crate) struct Declared {
    /// The manifest's path from the workspace root.
    manifest: String,
    /// The directory of the crate that declares it.
    krate: String,
    package: String,
    /// The name that code uses.
    name: String,
    /// The area that needs the entry: production code for `[dependencies]`,
    /// and test code for `[dev-dependencies]`.
    section: Area,
    rename: Option<String>,
    target: Option<String>,
}

impl Declared {
    fn key(&self) -> String {
        let kind = match self.section {
            Area::Build => "build",
            Area::Production => "normal",
            Area::Test => "dev",
        };
        let alias = self.rename.as_ref().map(|name| format!(" as {name}"));
        let target = self.target.as_ref().map(|cfg| format!(" target {cfg}"));
        format!(
            "{} {kind}{}{}",
            self.package,
            alias.unwrap_or_default(),
            target.unwrap_or_default()
        )
    }
}

/// The dependencies that the members' manifests declare, from the output of
/// `cargo metadata`.
pub(crate) fn declared(meta: &Value) -> Vec<Declared> {
    let root = Path::new(meta["workspace_root"].as_str().expect("workspace root"));
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let mut out = Vec::new();
    for pkg in metadata::packages(meta) {
        let manifest = Path::new(pkg["manifest_path"].as_str().expect("manifest path"))
            .strip_prefix(root)
            .expect("manifest in the checkout");
        let krate = manifest
            .parent()
            .and_then(Path::file_name)
            .expect("a member has a directory")
            .to_string_lossy();
        for dep in metadata::dependencies(pkg) {
            let package = metadata::name(dep).to_owned();
            let rename = text(&dep["rename"]);
            out.push(Declared {
                manifest: manifest.to_string_lossy().replace('\\', "/"),
                krate: krate.to_string(),
                name: rename.as_ref().unwrap_or(&package).replace('-', "_"),
                section: match dep["kind"].as_str() {
                    None => Area::Production,
                    Some("build") => Area::Build,
                    Some("dev") => Area::Test,
                    Some(kind) => panic!("unknown dependency kind {kind}"),
                },
                target: text(&dep["target"]),
                package,
                rename,
            });
        }
    }
    out
}

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    for dep in &facts.dependencies {
        let named = |area| facts.names.has(&dep.krate, &dep.name, area);
        // Production code can name a crate that has a dev entry too, one that
        // adds a feature for the tests.
        let (ok, code) = match dep.section {
            Area::Production => (named(Area::Production), "production code"),
            Area::Build => (named(Area::Build), "build script"),
            Area::Test => (named(Area::Production) || named(Area::Test), "code"),
        };
        if ok {
            continue;
        }
        // Test code can use a `[dependencies]` entry, so it needs one of its
        // own only when production code does not name the crate.
        let mut users = Vec::new();
        if named(Area::Production) {
            users.push("[dependencies] for production code");
        } else if named(Area::Test) {
            users.push("[dev-dependencies] for test code");
        }
        if named(Area::Build) {
            users.push("[build-dependencies] for the build script");
        }
        let fix = if users.is_empty() {
            "remove the entry".to_owned()
        } else {
            format!(
                "declare it in {}, and remove this entry",
                users.join(" and in ")
            )
        };
        out.push(Finding {
            rule: "R12.unnamed",
            path: dep.manifest.clone(),
            line: 1,
            test: false,
            subject: dep.manifest.clone(),
            key: dep.key(),
            message: format!(
                "the crate's {code} never names its dependency `{}`",
                dep.key()
            ),
            hint: format!(
                "{fix}; if the crate needs it unnamed, add it to ALLOWED \
                 (tests/conventions/main.rs) with the reason"
            ),
            allowed: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::declared;
    use crate::rules::{self, Exception};
    use crate::scan::Facts;
    use crate::scan::names::{self, Area};

    /// The facts of one crate, `demo`, with the given dependencies and code.
    fn facts(dependencies: &Value, code: &[(Area, &str)]) -> Facts {
        let mut facts = Facts {
            dependencies: declared(&json!({
                "workspace_root": "/w",
                "packages": [{
                    "manifest_path": "/w/crates/demo/Cargo.toml",
                    "dependencies": dependencies,
                }],
            })),
            ..Facts::default()
        };
        for (area, code) in code {
            let ast = syn::parse_file(code).expect("test source parses");
            facts.names.add("demo", *area, &names::file(&ast));
        }
        facts
    }

    /// The key and hint of each finding.
    fn found(dependencies: &Value, code: &[(Area, &str)]) -> Vec<(String, String)> {
        rules::enforced(&facts(dependencies, code))
            .into_iter()
            .map(|f| {
                assert_eq!(
                    (f.rule, f.subject.as_str()),
                    ("R12.unnamed", "crates/demo/Cargo.toml")
                );
                (f.key, f.hint)
            })
            .collect()
    }

    const USE: &str = "use some_dep::X;";
    const TEST_USE: &str = "#[cfg(test)] mod tests { use some_dep::X; }";

    #[test]
    fn each_section_needs_the_code_that_it_serves_to_name_the_entry() {
        use Area::{Build, Production, Test};
        for (kind, code, expected) in [
            (None, vec![(Production, USE)], None),
            (None, vec![], Some("remove the entry")),
            (None, vec![(Test, USE)], Some("[dev-dependencies]")),
            (
                None,
                vec![(Production, TEST_USE)],
                Some("[dev-dependencies]"),
            ),
            (None, vec![(Build, USE)], Some("[build-dependencies]")),
            (
                None,
                vec![(Build, USE), (Test, USE)],
                Some("[dev-dependencies] for test code and in [build-dependencies] for the build"),
            ),
            (Some("dev"), vec![(Test, USE)], None),
            (Some("dev"), vec![(Production, TEST_USE)], None),
            (Some("dev"), vec![(Production, USE)], None),
            (Some("dev"), vec![], Some("remove the entry")),
            (
                Some("dev"),
                vec![(Build, USE)],
                Some("[build-dependencies]"),
            ),
            (Some("build"), vec![(Build, USE)], None),
            (Some("build"), vec![], Some("remove the entry")),
            (
                Some("build"),
                vec![(Production, USE)],
                Some("[dependencies]"),
            ),
        ] {
            let findings = found(&json!([{"name": "some-dep", "kind": kind}]), &code);
            let case = format!("{kind:?} {code:?}: {findings:?}");
            match expected {
                None => assert!(findings.is_empty(), "{case}"),
                Some(fix) => {
                    assert_eq!(findings.len(), 1, "{case}");
                    assert!(findings[0].1.contains(fix), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_renamed_dependency_goes_by_its_alias() {
        let renamed = json!([{"name": "some-dep", "rename": "short-name"}]);
        let findings = found(&renamed, &[(Area::Production, USE)]);
        assert_eq!(findings[0].0, "some-dep normal as short-name");
        let named = found(&renamed, &[(Area::Production, "use short_name::X;")]);
        assert!(named.is_empty(), "{named:?}");
    }

    #[test]
    fn code_under_a_cfg_names_optional_and_target_entries() {
        let entry = json!([
            {"name": "some-dep", "optional": true},
            {"name": "some-dep", "target": "cfg(windows)"},
        ]);
        let keys: Vec<String> = found(&entry, &[]).into_iter().map(|f| f.0).collect();
        assert_eq!(
            keys,
            ["some-dep normal", "some-dep normal target cfg(windows)"]
        );
        let code = "#[cfg(all(windows, feature = \"x\"))] fn f() { some_dep::go(); }";
        let named = found(&entry, &[(Area::Production, code)]);
        assert!(named.is_empty(), "{named:?}");
    }

    #[test]
    fn another_crates_code_does_not_name_the_entry() {
        let mut facts = facts(&json!([{"name": "some-dep"}]), &[]);
        let ast = syn::parse_file(USE).unwrap();
        facts
            .names
            .add("other", Area::Production, &names::file(&ast));
        assert_eq!(rules::enforced(&facts).len(), 1);
    }

    #[test]
    fn an_exception_goes_stale_once_the_code_names_the_entry_or_the_manifest_drops_it() {
        let entry = Exception {
            identity: ("R12.unnamed", "crates/demo/Cargo.toml", "some-dep normal"),
            count: 1,
            reason: "turns on a feature of a crate deeper in the graph",
        };
        let errors = |dependencies: &Value, code: &[(Area, &str)]| {
            let results = rules::check(&facts(dependencies, code), None, &[entry]);
            assert!(!results.findings.iter().any(rules::Finding::enforced));
            results.exception_errors.join("\n")
        };
        let declared = json!([{"name": "some-dep"}]);
        assert_eq!(errors(&declared, &[]), "");
        for stale in [
            errors(&declared, &[(Area::Production, USE)]),
            errors(&json!([]), &[]),
        ] {
            assert!(stale.contains("Remove the stale entry"), "{stale}");
        }
    }
}
