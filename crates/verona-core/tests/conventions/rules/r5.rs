//! R5 (#726): a definition is not repeated across crates.
//!
//! In production code, counting only plain `pub` items:
//!
//! - `R5.id`: no type whose name ends in `Id` is defined in two crates. This
//!   counts the types that workspace macros such as `define_id!` and
//!   `string_id!` generate.
//! - `R5.macro`: no `macro_rules!` macro is defined in two crates.
//! - `R5.const`: no `const` or `static` with the same name and the same
//!   string value is defined in two crates.
//!
//! In production and test code alike:
//!
//! - `R5.tempdir`: only `verona-testkit` defines a struct named `TempDir`.
//!   `tempfile::TempDir` is a workspace dependency.
//!
//! Measured but not enforced, because most hits are false positives:
//!
//! - `~R5.type`: any other type name defined in two crates. Generic names
//!   such as `Settings`, `Error` and `Entry` collide by accident.
//! - `~R5.const_name`: a constant name defined in two crates with different
//!   values, or with values that are not strings. Two schemas can both be at
//!   version 1.
//!
//! The subject is the name, and the key is the crate, except for
//! `R5.tempdir`, whose subject is the file and whose key is the struct's
//! item-scoped name. Two definitions in one crate are not a finding.

use std::collections::BTreeMap;

use crate::rules::Finding;
use crate::scan::{Def, Facts, Kind, Value};

/// The only crate that may define a `TempDir`.
const TEMPDIR_HOME: &str = "verona-testkit";

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    tempdir(facts, out);
    repeated(facts, out);
}

fn tempdir(facts: &Facts, out: &mut Vec<Finding>) {
    for def in &facts.defs {
        if def.kind == Kind::Struct && def.name == "TempDir" && def.krate != TEMPDIR_HOME {
            out.push(Finding {
                rule: "R5.tempdir",
                path: def.path.clone(),
                line: def.line,
                test: false,
                subject: def.path.clone(),
                key: def.key(),
                message: "a hand-written `TempDir` repeats tempfile::TempDir".to_owned(),
                hint: format!(
                    "use tempfile::TempDir (a workspace dependency), or one helper in {TEMPDIR_HOME}"
                ),
                allowed: None,
            });
        }
    }
}

/// Which names can collide: types, constants and statics, and macros each
/// have their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Namespace {
    Type,
    Const,
    Macro,
}

fn repeated(facts: &Facts, out: &mut Vec<Finding>) {
    let mut by_name: BTreeMap<(Namespace, &str), BTreeMap<&str, Vec<&Def>>> = BTreeMap::new();
    for def in facts.defs.iter().filter(|d| d.public && !d.test) {
        let namespace = if def.kind.is_type() {
            Namespace::Type
        } else if def.kind.is_const() {
            Namespace::Const
        } else {
            Namespace::Macro
        };
        by_name
            .entry((namespace, &def.name))
            .or_default()
            .entry(&def.krate)
            .or_default()
            .push(def);
    }
    for ((namespace, name), crates) in &by_name {
        if crates.len() < 2 {
            continue;
        }
        let names: Vec<&str> = crates.keys().copied().collect();
        let all = crates.values().flat_map(|defs| defs.iter().copied());
        match namespace {
            Namespace::Type if name.len() > 2 && name.ends_with("Id") => {
                report("R5.id", name, &names, all, out);
            }
            Namespace::Type => report("~R5.type", name, &names, all, out),
            Namespace::Macro => report("R5.macro", name, &names, all, out),
            Namespace::Const => constants(name, &names, crates, out),
        }
    }
}

/// Splits same-named constants into those that share a string value with a
/// constant in another crate (`R5.const`) and the rest (`~R5.const_name`).
fn constants(
    name: &str,
    names: &[&str],
    crates: &BTreeMap<&str, Vec<&Def>>,
    out: &mut Vec<Finding>,
) {
    let mut by_value: BTreeMap<&str, BTreeMap<&str, Vec<&Def>>> = BTreeMap::new();
    let mut rest: Vec<&Def> = Vec::new();
    for (krate, defs) in crates {
        for def in defs {
            match &def.value {
                Some(Value::Str(value)) => by_value
                    .entry(value)
                    .or_default()
                    .entry(krate)
                    .or_default()
                    .push(def),
                _ => rest.push(def),
            }
        }
    }
    for same in by_value.into_values() {
        if same.len() >= 2 {
            let shared: Vec<&str> = same.keys().copied().collect();
            let defs = same.into_values().flatten();
            report("R5.const", name, &shared, defs, out);
        } else {
            rest.extend(same.into_values().flatten());
        }
    }
    report("~R5.const_name", name, names, rest.into_iter(), out);
}

/// Reports each definition in `defs` of a name defined in the crates
/// `names`.
fn report<'a>(
    rule: &'static str,
    name: &str,
    names: &[&str],
    defs: impl Iterator<Item = &'a Def>,
    out: &mut Vec<Finding>,
) {
    let (what, hint) = match rule {
        "R5.const" => (
            " with the same value",
            "keep one constant in the lowest crate that every user depends on, and import it",
        ),
        "~R5.const_name" => (
            " with different values",
            "check whether they mean the same thing",
        ),
        _ => (
            "",
            "keep one definition, in verona-types or the lowest crate that every user depends on, and import it",
        ),
    };
    for def in defs {
        let generated = def
            .generated_by
            .as_ref()
            .map_or_else(String::new, |m| format!(" (by `{m}!`)"));
        out.push(Finding {
            rule,
            path: def.path.clone(),
            line: def.line,
            test: false,
            subject: name.to_owned(),
            key: def.krate.clone(),
            message: format!(
                "`{name}`{generated} is defined{what} in {} crates: {}",
                names.len(),
                names.join(", ")
            ),
            hint: hint.to_owned(),
            allowed: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::rules::{Finding, assert_none, enforced_in};

    fn rules(findings: &[Finding]) -> Vec<(&str, &str, &str)> {
        findings
            .iter()
            .map(|f| (f.rule, f.subject.as_str(), f.key.as_str()))
            .collect()
    }

    #[test]
    fn a_tempdir_outside_the_testkit_is_reported_even_in_test_code() {
        let code = "#[cfg(test)]\nmod tests {\n    struct TempDir(std::path::PathBuf);\n}\n";
        let found = enforced_in(&[("verona-store", "crates/verona-store/src/a.rs", code)]);
        assert_eq!(
            rules(&found),
            [(
                "R5.tempdir",
                "crates/verona-store/src/a.rs",
                "mod tests::struct TempDir"
            )]
        );
        assert!(
            found[0]
                .to_string()
                .contains("crates/verona-store/src/a.rs:3")
        );

        let found = enforced_in(&[("verona-testkit", "crates/verona-testkit/src/a.rs", code)]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_string_constant_in_two_crates_is_reported_only_with_the_same_value() {
        let same = [
            (
                "verona-a",
                "crates/verona-a/src/lib.rs",
                r#"pub const SESSIONS_DIR: &str = "sessions";"#,
            ),
            (
                "verona-b",
                "crates/verona-b/src/lib.rs",
                r#"pub static SESSIONS_DIR: &str = "sessions";"#,
            ),
        ];
        assert_eq!(
            rules(&enforced_in(&same)),
            [
                ("R5.const", "SESSIONS_DIR", "verona-a"),
                ("R5.const", "SESSIONS_DIR", "verona-b"),
            ]
        );

        let different = [
            same[0],
            (
                "verona-b",
                "crates/verona-b/src/lib.rs",
                r#"pub const SESSIONS_DIR: &str = "runs";"#,
            ),
        ];
        assert_none(&enforced_in(&different));

        let numbers = [
            (
                "verona-a",
                "crates/verona-a/src/lib.rs",
                "pub const V: u32 = 1;",
            ),
            (
                "verona-b",
                "crates/verona-b/src/lib.rs",
                "pub const V: u32 = 1;",
            ),
        ];
        assert_none(&enforced_in(&numbers));

        let private = [
            same[0],
            (
                "verona-b",
                "crates/verona-b/src/lib.rs",
                r#"pub(crate) const SESSIONS_DIR: &str = "sessions";"#,
            ),
        ];
        assert_none(&enforced_in(&private));
    }

    #[test]
    fn an_id_type_that_a_macro_generates_in_two_crates_is_reported() {
        let types = (
            "verona-types",
            "crates/verona-types/src/newtype.rs",
            "#[macro_export]\nmacro_rules! string_id {\n    ($(#[$m:meta])* $vis:vis struct $name:ident(String);) => {\n        $vis struct $name(String);\n    };\n}\n",
        );
        let catalog = (
            "verona-catalog",
            "crates/verona-catalog/src/model.rs",
            "verona_types::string_id! {\n    /// A provider.\n    pub struct ProviderId(String);\n}\n",
        );
        let roles = (
            "verona-roles",
            "crates/verona-roles/src/prefs.rs",
            "pub struct ProviderId(String);",
        );
        let found = enforced_in(&[types, catalog, roles]);
        assert_eq!(
            rules(&found),
            [
                ("R5.id", "ProviderId", "verona-catalog"),
                ("R5.id", "ProviderId", "verona-roles"),
            ]
        );
        assert_eq!(found[0].line, 3);
        assert!(found[0].message.contains("by `string_id!`"));

        let private = (
            "verona-roles",
            "crates/verona-roles/src/prefs.rs",
            "verona_types::string_id! {\n    pub(crate) struct ProviderId(String);\n}\n",
        );
        assert_none(&enforced_in(&[types, catalog, private]));

        let in_tests = (
            "verona-roles",
            "crates/verona-roles/src/prefs.rs",
            "#[cfg(test)]\nmod tests {\n    verona_types::string_id! {\n        pub struct ProviderId(String);\n    }\n}\n",
        );
        assert_none(&enforced_in(&[types, catalog, in_tests]));
    }

    #[test]
    fn a_macro_that_hard_codes_pub_generates_a_public_type() {
        let model = (
            "verona-model",
            "crates/verona-model/src/id.rs",
            "macro_rules! define_id {\n    ($name:ident, $prefix:literal) => { pub struct $name(u128); };\n}\ndefine_id!(\n    /// A command.\n    CommandId,\n    \"cmd\"\n);\n",
        );
        let protocol = (
            "verona-protocol",
            "crates/verona-protocol/src/command.rs",
            "pub struct CommandId(String);",
        );
        assert_eq!(
            rules(&enforced_in(&[model, protocol])),
            [
                ("R5.id", "CommandId", "verona-model"),
                ("R5.id", "CommandId", "verona-protocol"),
            ]
        );
    }

    #[test]
    fn a_macro_call_that_lists_several_types_defines_each() {
        let model = (
            "verona-model",
            "crates/verona-model/src/id.rs",
            "macro_rules! define_id {\n    ($($name:ident, $prefix:literal;)+) => { $(pub struct $name(u128);)+ };\n}\ndefine_id! {\n    /// A session.\n    SessionId, \"ses\";\n\n    /// A command.\n    CommandId, \"cmd\";\n}\n",
        );
        let protocol = (
            "verona-protocol",
            "crates/verona-protocol/src/command.rs",
            "pub struct CommandId(String);",
        );
        let found = enforced_in(&[model, protocol]);
        assert_eq!(
            rules(&found),
            [
                ("R5.id", "CommandId", "verona-model"),
                ("R5.id", "CommandId", "verona-protocol"),
            ]
        );
        assert_eq!(found[0].line, 9);
    }

    #[test]
    fn a_macro_in_two_crates_is_reported_but_not_one_in_test_code() {
        let a = (
            "verona-a",
            "crates/verona-a/src/lib.rs",
            "macro_rules! check { () => {}; }",
        );
        let b = (
            "verona-b",
            "crates/verona-b/src/lib.rs",
            "macro_rules! check { () => {}; }",
        );
        assert_eq!(
            rules(&enforced_in(&[a, b])),
            [
                ("R5.macro", "check", "verona-a"),
                ("R5.macro", "check", "verona-b"),
            ]
        );
        let b_test = (
            "verona-b",
            "crates/verona-b/src/lib.rs",
            "#[test]\nfn t() {\n    macro_rules! check { () => {}; }\n}\n",
        );
        assert_none(&enforced_in(&[a, b_test]));
    }

    #[test]
    fn a_staged_alias_and_a_generic_type_name_are_not_duplicate_definitions() {
        let catalog = (
            "verona-catalog",
            "crates/verona-catalog/src/model.rs",
            "pub struct ModelId(String);\npub struct Settings;",
        );
        let provider = (
            "verona-provider",
            "crates/verona-provider/src/request.rs",
            "#[deprecated(note = \"#759\")]\npub type ModelId = verona_catalog::ModelId;\npub struct Settings;",
        );
        let caller = (
            "verona-cli",
            "crates/verona-cli/src/main.rs",
            r##"#[expect(deprecated, reason = "#759")]
               fn display(_: verona_provider::request::ModelId) {}"##,
        );
        assert_none(&enforced_in(&[catalog, provider, caller]));
    }
}
