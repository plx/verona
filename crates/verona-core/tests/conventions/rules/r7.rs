//! R7 (#726): a shared name is spelled as a string literal in one crate
//! only.
//!
//! In production code, the same literal must not appear in two crates when
//! it is
//!
//! - `R7.env`: an environment variable's name, written in
//!   `SCREAMING_SNAKE_CASE` with at least one underscore, such as
//!   `VERONA_LOG`; or
//! - `R7.file`: a well-known file or directory name from [`WELL_KNOWN`], or
//!   a name shaped like `name.toml`, `name.json`, `name.md` or `name.db`.
//!
//! The crate that owns the name defines it once as a `pub const`, and the
//! others import it. The subject is the literal, and the key is the crate.
//!
//! `R7.reserved` (#1206): an environment variable that starts with
//! `VERONA_` is in [`RESERVED_ENV_VARS`] when production code names it, to
//! read it or to set it for a child process. The configuration loader takes
//! any other `VERONA_*` variable for a setting. The sandbox worker sets one
//! too, so this rule also reads the separate projects that ship
//! ([`Facts::separate_literals`]). It does not see a name that is put
//! together at run time, sits inside a longer string such as a shell
//! command, or has the `__` that separates configuration keys.
//!
//! Literals in attributes are skipped, and so are literals inside
//! [`COMPILE_TIME_MACROS`] and `include_*`, whose values are fixed when the
//! crate compiles. A name that is spelled more than once within one crate
//! is not a finding.

use std::collections::BTreeMap;

use verona_config::layer::{ENV_PREFIX, RESERVED_ENV_VARS};

use crate::rules::Finding;
use crate::scan::{Facts, Literal};

/// Well-known file and directory names.
pub(crate) const WELL_KNOWN: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    "SKILL.md",
    ".mcp.json",
    ".claude",
    ".agents",
    ".verona",
    ".git",
    ".gitignore",
];

/// The extensions of file names that R7 counts.
const EXTENSIONS: &[&str] = &["toml", "json", "md", "db"];

/// Macros whose string arguments are fixed at compile time. Macros whose
/// name starts with `include` are skipped too.
pub(crate) const COMPILE_TIME_MACROS: &[&str] = &["env", "option_env", "concat"];

/// `SCREAMING_SNAKE_CASE` with at least one underscore, such as
/// `VERONA_LOG`.
pub(crate) fn is_env_var(value: &str) -> bool {
    value.len() >= 4
        && value.contains('_')
        && value.starts_with(|c: char| c.is_ascii_uppercase())
        && value.split('_').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        })
}

/// A name from [`WELL_KNOWN`], or `name.ext` with an extension from
/// [`EXTENSIONS`].
pub(crate) fn is_file_name(value: &str) -> bool {
    if WELL_KNOWN.contains(&value) {
        return true;
    }
    let Some((stem, extension)) = value.rsplit_once('.') else {
        return false;
    };
    let stem = stem.trim_start_matches('.');
    !stem.is_empty()
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && EXTENSIONS.contains(&extension)
}

/// Whether the scan keeps a literal for R7.
pub(crate) fn is_candidate(value: &str) -> bool {
    is_env_var(value) || is_file_name(value)
}

pub(crate) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    check_spelling(facts, out);
    check_reserved(facts, out);
}

fn check_reserved(facts: &Facts, out: &mut Vec<Finding>) {
    let literals = facts.literals.iter().chain(&facts.separate_literals);
    for literal in literals.filter(|l| !l.test) {
        let value = &literal.value;
        if !is_env_var(value)
            || !value.starts_with(ENV_PREFIX)
            || RESERVED_ENV_VARS.contains(&value.as_str())
        {
            continue;
        }
        out.push(Finding {
            rule: "R7.reserved",
            path: literal.path.clone(),
            line: literal.line,
            test: false,
            subject: value.clone(),
            key: literal.krate.clone(),
            message: format!("the configuration loader takes {value} for a setting"),
            hint: "add it to RESERVED_ENV_VARS in crates/verona-config/src/layer.rs".to_owned(),
            allowed: None,
        });
    }
}

fn check_spelling(facts: &Facts, out: &mut Vec<Finding>) {
    let mut by_value: BTreeMap<&str, BTreeMap<&str, Vec<&Literal>>> = BTreeMap::new();
    for literal in facts.literals.iter().filter(|l| !l.test) {
        by_value
            .entry(&literal.value)
            .or_default()
            .entry(&literal.krate)
            .or_default()
            .push(literal);
    }
    for (value, crates) in &by_value {
        if crates.len() < 2 {
            continue;
        }
        let rule = if is_env_var(value) {
            "R7.env"
        } else {
            "R7.file"
        };
        let names: Vec<&str> = crates.keys().copied().collect();
        for (krate, literals) in crates {
            for literal in literals {
                out.push(Finding {
                    rule,
                    path: literal.path.clone(),
                    line: literal.line,
                    test: false,
                    subject: (*value).to_owned(),
                    key: (*krate).to_owned(),
                    message: format!(
                        "\"{value}\" is spelled out in {} crates: {}",
                        names.len(),
                        names.join(", ")
                    ),
                    hint:
                        "define it once as a `pub const` in the crate that owns it, and import that"
                            .to_owned(),
                    allowed: None,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_env_var, is_file_name};
    use crate::rules::{assert_none, enforced, enforced_in};
    use crate::scan::Facts;

    #[test]
    fn names_are_classified_by_their_shape() {
        for env in [
            "VERONA_LOG",
            "XDG_CONFIG_HOME",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
        ] {
            assert!(is_env_var(env), "{env}");
        }
        for not_env in [
            "HOME",
            "PATH",
            "A_B",
            "Verona_LOG",
            "VERONA__LOG",
            "_VERONA",
        ] {
            assert!(!is_env_var(not_env), "{not_env}");
        }
        for file in [
            "AGENTS.md",
            ".git",
            ".mcp.json",
            "config.toml",
            "catalog.db",
        ] {
            assert!(is_file_name(file), "{file}");
        }
        for not_file in ["*.md", "a b.md", "notes.txt", "md", "src/lib.rs"] {
            assert!(!is_file_name(not_file), "{not_file}");
        }
    }

    #[test]
    fn an_environment_variable_in_two_crates_is_reported() {
        let telemetry = (
            "verona-telemetry",
            "crates/verona-telemetry/src/init.rs",
            r#"pub const LOG_ENV_VAR: &str = "VERONA_LOG";"#,
        );
        let config = (
            "verona-config",
            "crates/verona-config/src/layer.rs",
            "pub fn reserved() -> Vec<String> {\n    vec![format!(\"{}\", \"VERONA_LOG\")]\n}\n",
        );
        let found = enforced_in(&[telemetry, config]);
        let shown: Vec<(&str, &str, &str, usize)> = found
            .iter()
            .map(|f| (f.rule, f.subject.as_str(), f.key.as_str(), f.line))
            .collect();
        assert_eq!(
            shown,
            [
                ("R7.env", "VERONA_LOG", "verona-config", 2),
                ("R7.env", "VERONA_LOG", "verona-telemetry", 1),
            ]
        );
    }

    #[test]
    fn literals_in_tests_attributes_and_compile_time_macros_are_skipped() {
        let telemetry = (
            "verona-telemetry",
            "crates/verona-telemetry/src/init.rs",
            r#"pub const LOG_ENV_VAR: &str = "VERONA_LOG";"#,
        );
        let in_test = (
            "verona-cli",
            "crates/verona-cli/src/main.rs",
            "#[cfg(test)]\nmod tests {\n    const LOG: &str = \"VERONA_LOG\";\n}\n",
        );
        let in_attribute = (
            "verona-cli",
            "crates/verona-cli/src/main.rs",
            "/// Reads VERONA_LOG.\n#[serde(rename = \"VERONA_LOG\")]\npub struct Log;\n",
        );
        let at_compile_time = (
            "verona-cli",
            "crates/verona-cli/src/main.rs",
            "const LOG: Option<&str> = option_env!(\"VERONA_LOG\");\nconst DOC: &str = include_str!(\"VERONA_LOG\");\nfn f() { let _ = json!({ \"a\": concat!(\"VERONA_LOG\") }); }\n",
        );
        for other in [in_test, in_attribute, at_compile_time] {
            assert_none(&enforced_in(&[telemetry, other]));
        }
    }

    #[test]
    fn a_verona_variable_that_the_loader_does_not_reserve_is_reported() {
        let source = |name: &str| {
            format!(
                "fn start(command: &mut Command) {{ command.env(\"{name}\", \"1\"); }}\n\
                 #[cfg(test)]\nmod tests {{ const CHILD: &str = \"VERONA_CHILD\"; }}\n"
            )
        };
        let path = "crates/verona-exec/src/process.rs";
        for name in ["VERONA_PROXY", "VERONA_LOG", "OTHER_LEASE"] {
            assert_none(&enforced_in(&[("verona-exec", path, &source(name))]));
        }
        let scan = |separate: bool| {
            let mut facts = Facts::from_sources(&[("verona-exec", path, &source("VERONA_LEASE"))]);
            if separate {
                facts.separate_literals = std::mem::take(&mut facts.literals);
            }
            enforced(&facts)
        };
        for separate in [false, true] {
            let found = scan(separate);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(
                found[0].identity(),
                ("R7.reserved", "VERONA_LEASE", "verona-exec")
            );
        }
    }

    #[test]
    fn the_sandbox_worker_is_read_for_the_variables_it_sets() {
        let literals = &crate::workspace().facts.separate_literals;
        assert!(
            literals.iter().any(|l| !l.test
                && l.path.starts_with("crates/verona-sandbox/nono/src/")
                && l.value == "VERONA_PROXY"),
            "{literals:?}"
        );
    }

    #[test]
    fn the_os_variable_exception_is_per_crate_and_counted() {
        let checkpoint = (
            "verona-checkpoint",
            "crates/verona-checkpoint/src/git.rs",
            r#"fn command() { pass("XDG_CONFIG_HOME"); }"#,
        );
        let exec = (
            "verona-exec",
            "crates/verona-exec/src/login.rs",
            r#"const STARTUP: &[&str] = &["XDG_CONFIG_HOME"];"#,
        );
        assert_none(&enforced_in(&[checkpoint, exec]));
        for krate in ["verona-another", "verona-exec"] {
            let path = format!("crates/{krate}/src/other.rs");
            let extra = (
                krate,
                path.as_str(),
                r#"fn read() { get("XDG_CONFIG_HOME"); }"#,
            );
            let found = enforced_in(&[checkpoint, exec, extra]);
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].identity(), ("R7.env", "XDG_CONFIG_HOME", krate));
            assert_eq!(found[0].path, path);
        }
    }

    #[test]
    fn independent_file_spellings_do_not_excuse_a_third_use() {
        let marker = (
            "verona-types",
            "crates/verona-types/src/layout.rs",
            r#"pub const GIT_MARKER: &str = ".git";"#,
        );
        let remote = (
            "verona-config",
            "crates/verona-config/src/paths.rs",
            r#"fn remote(path: &str) { path.strip_suffix(".git"); }"#,
        );
        let native = (
            "verona-config",
            "crates/verona-config/src/load.rs",
            r#"const PROJECT_FILE: &str = "config.toml";
               const USER_FILE: &str = "config.toml";
               const PERSONAL_FILE: &str = "config.toml";"#,
        );
        let codex = (
            "verona-instructions",
            "crates/verona-instructions/src/layouts.rs",
            r#"fn probe() { codex.join("config.toml"); }"#,
        );
        for (name, first, second) in [(".git", marker, remote), ("config.toml", native, codex)] {
            assert_none(&enforced_in(&[first, second]));
            for krate in ["verona-other", "verona-config"] {
                let path = format!("crates/{krate}/src/unrelated.rs");
                let code = format!(r#"fn probe() {{ root.join("{name}"); }}"#);
                let extra = (krate, path.as_str(), code.as_str());
                let found = enforced_in(&[first, second, extra]);
                assert_eq!(found.len(), 1, "{found:?}");
                assert_eq!(found[0].identity(), ("R7.file", name, krate));
                assert_eq!(found[0].path, path);
            }
        }
    }
}
