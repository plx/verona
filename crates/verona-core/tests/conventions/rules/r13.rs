//! R13 (#770): only `verona_instructions::config_root` makes a `ConfigRoot`.
//!
//! `R13.config_root`: no production code writes a path that ends in
//! `ConfigRoot::new`, except the one function that
//! [`crate::ALLOWED`] names. A `ConfigRoot` says that a directory is the one
//! that configuration, commands, hooks and workspace trust are read from. Code
//! that wraps the working directory in one brings back the lookup that #487
//! fixed. A test may make one for a directory of its own.
//!
//! The subject is the file, and the key is the items around the call, such as
//! `fn config_root`, or `file` at the top of the file.
//!
//! # Limits
//!
//! The rule matches the type's name, so it does not see a `ConfigRoot` that a
//! `use` or a type alias renames, or `Self::new` in the type's own `impl`.

use crate::rules::Finding;
use crate::scan::Facts;

/// Whether a written path names the constructor of `ConfigRoot`.
pub(crate) fn reserves(path: &str) -> bool {
    let mut segments = path.rsplit("::");
    (segments.next(), segments.next()) == (Some("new"), Some("ConfigRoot"))
}

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    for root in facts.config_roots.iter().filter(|root| !root.test) {
        let scope = if root.scope.is_empty() {
            "file"
        } else {
            &root.scope
        };
        out.push(Finding {
            rule: "R13.config_root",
            path: root.path.clone(),
            line: root.line,
            test: false,
            subject: root.path.clone(),
            key: scope.to_owned(),
            message: format!("`{}` takes a directory for the config root", root.name),
            hint: "get it from verona_instructions::config_root, or take a &ConfigRoot from the \
                   caller"
                .to_owned(),
            allowed: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::rules::enforced_in;

    const FILE: &str = "crates/verona-a/src/lib.rs";

    #[test]
    fn production_code_that_makes_a_config_root_is_reported() {
        let code = "\
use verona_types::ConfigRoot;
fn called(cwd: AbsolutePath) { load(&ConfigRoot::new(cwd)); }
fn full(cwd: AbsolutePath) { load(&verona_types::ConfigRoot::new(cwd)); }
fn passed(cwd: Option<AbsolutePath>) { cwd.map(ConfigRoot::new); }
fn in_a_macro(cwd: AbsolutePath) { trace!(root = ConfigRoot::new(cwd)); }
";
        let findings = enforced_in(&[("verona-a", FILE, code)]);
        let keys: Vec<_> = findings
            .iter()
            .map(|f| {
                assert_eq!((f.rule, f.subject.as_str()), ("R13.config_root", FILE));
                (f.key.as_str(), f.line)
            })
            .collect();
        let expected = ["fn called", "fn full", "fn passed", "fn in_a_macro"];
        assert_eq!(keys, expected.into_iter().zip(2..).collect::<Vec<_>>());
    }

    #[test]
    fn tests_and_other_names_are_not_reported() {
        let code = "\
fn found(cwd: &AbsolutePath) { load(&config_root(cwd)); Root::new(cwd); ConfigRoot::newer(cwd); }
// ConfigRoot::new(cwd)
fn taken(root: &ConfigRoot) { WorkspaceTrust::new(root); }
#[cfg(test)]
mod tests {
    fn helper(dir: AbsolutePath) -> ConfigRoot { ConfigRoot::new(dir) }
}
";
        assert_eq!(enforced_in(&[("verona-a", FILE, code)]), []);
    }
}
