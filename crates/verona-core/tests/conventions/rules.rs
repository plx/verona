//! The rules (#726) and what they report.
//!
//! Each rule is a module here. A rule reads the [`Facts`] that
//! [`crate::scan::file`] gathers from each parsed file, so its tests can run
//! it on in-memory sources ([`Facts::from_sources`]). A new rule adds a
//! module, calls it from [`check`], and adds its family to
//! [`crate::FAMILIES`] with a test in `main.rs`.

pub(crate) mod glossary;
mod migrations;
pub(crate) mod r1;
pub(crate) mod r10;
pub(crate) mod r11;
pub(crate) mod r12;
pub(crate) mod r13;
pub(crate) mod r14;
pub(crate) mod r2;
pub(crate) mod r5;
pub(crate) mod r6;
pub(crate) mod r7;
pub(crate) mod r8;
pub(crate) mod r9;

use std::collections::BTreeSet;
use std::fmt;

pub(crate) use crate::debt::family;
use crate::scan::{Facts, Ty};

/// Rule, subject and key, shared by the baseline and the exceptions.
pub(crate) type Identity<'a> = (&'a str, &'a str, &'a str);

#[derive(Debug, Clone, Copy)]
pub(crate) struct Exception {
    pub(crate) identity: Identity<'static>,
    pub(crate) count: usize,
    pub(crate) reason: &'static str,
}

/// One violation of a rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    /// The rule's code, such as `R5.id`: the family, a dot and the rule.
    /// A code that starts with `~` is measured but never enforced.
    pub(crate) rule: &'static str,
    pub(crate) path: String,
    pub(crate) line: usize,
    /// Whether this is a test-only observation. R5's `TempDir` and migration
    /// checks, R9 and R11 enforce both production and test code.
    pub(crate) test: bool,
    /// What [`crate::ALLOWED`] and the baseline match: a file for a rule
    /// about one file, or the name or literal for a rule across crates.
    pub(crate) subject: String,
    /// Where the finding is, without a line number: an item-scoped name such
    /// as `mod tests::struct TempDir` or `impl Catalog::fn get.model`, a
    /// crate, or a file.
    pub(crate) key: String,
    pub(crate) message: String,
    /// How to fix it.
    pub(crate) hint: String,
    /// The reason from [`crate::ALLOWED`], when an entry excuses it.
    pub(crate) allowed: Option<&'static str>,
}

impl Finding {
    pub(crate) fn identity(&self) -> Identity<'_> {
        (self.rule, &self.subject, &self.key)
    }

    /// The rule's family, such as `R5`: the code before the first dot.
    pub(crate) fn family(&self) -> &str {
        family(self.rule)
    }

    /// Whether the finding counts: an enforced rule, in production code,
    /// with no [`crate::ALLOWED`] entry.
    pub(crate) fn enforced(&self) -> bool {
        !self.rule.starts_with('~') && !self.test && self.allowed.is_none()
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}:{}: {}\n    fix: {}",
            self.rule, self.path, self.line, self.message, self.hint
        )
    }
}

#[derive(Debug)]
pub(crate) struct Results {
    pub(crate) findings: Vec<Finding>,
    pub(crate) exception_errors: Vec<String>,
}

/// Runs every rule on the workspace's facts. The glossary check runs only
/// when its table parsed. Excused findings stay in the list for the report.
pub(crate) fn check(
    facts: &Facts,
    table: Option<&[glossary::Row]>,
    exceptions: &[Exception],
) -> Results {
    let mut out = Vec::new();
    r1::check(facts, table, &mut out);
    r2::check(facts, table, &mut out);
    r5::check(facts, &mut out);
    migrations::check(facts, &mut out);
    r6::check(facts, &mut out);
    r7::check(facts, &mut out);
    r8::check(facts, &mut out);
    r9::check(facts, &mut out);
    r10::check(facts, &mut out);
    r11::check(facts, &mut out);
    r12::check(facts, &mut out);
    r13::check(facts, &mut out);
    r14::check(facts, &mut out);
    if let Some(rows) = table {
        glossary::check(rows, facts, &mut out);
    }
    out.sort_by(|a, b| (&a.path, a.line, a.rule).cmp(&(&b.path, b.line, b.rule)));
    Results {
        exception_errors: apply_exceptions(&mut out, exceptions),
        findings: out,
    }
}

/// Mark at most the approved count, leaving every extra occurrence for
/// the baseline check. A stale or exceeded count also fails on its own.
fn apply_exceptions(findings: &mut [Finding], exceptions: &[Exception]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in exceptions {
        let (rule, subject, key) = entry.identity;
        let at = format!("ALLOWED {rule} `{subject}` in {key} ({})", entry.reason);
        let problem = if !seen.insert(entry.identity) {
            Some("repeats an earlier entry. Remove the duplicate")
        } else if !crate::FAMILIES.contains(&family(rule)) {
            Some("needs an enforced rule")
        } else if rule == "R5.migration" || (rule == "R5.retire" && entry.count != 1) {
            Some("can excuse only one named public compatibility path under R5.retire")
        } else if rule == "R9.dependency" && entry.count != 1 {
            Some("can excuse only one exact Cargo dependency declaration")
        } else if rule == "R9.backend"
            && (subject.contains('*')
                || key.contains("::*")
                || (entry.count != 1 && (key.contains(" / macro ") || key.contains(" / method "))))
        {
            Some("requires a specific logging site and can excuse a macro or field write only once")
        } else if entry.reason.trim().is_empty() {
            Some("needs a nonblank reason")
        } else if entry.count == 0 {
            Some("needs a positive count")
        } else {
            None
        };
        if let Some(problem) = problem {
            errors.push(format!("{at} {problem}"));
            continue;
        }
        let count = entry.count;
        let mut found = 0;
        for finding in findings
            .iter_mut()
            .filter(|f| f.enforced() && f.identity() == entry.identity)
        {
            found += 1;
            if found <= count {
                finding.allowed = Some(entry.reason);
            }
        }
        if found != count {
            let fix = if found > count {
                "Fix the extra findings"
            } else if found == 0 {
                "Remove the stale entry"
            } else {
                "Lower the count"
            };
            errors.push(format!("{at} expected {count}, found {found}. {fix}"));
        }
    }
    errors
}

/// In-memory fixtures cover only part of the workspace, so they check the
/// findings without requiring all workspace exceptions to be present.
pub(crate) fn run(facts: &Facts, table: Option<&[glossary::Row]>) -> Vec<Finding> {
    check(facts, table, &crate::allowed()).findings
}

/// Whether a type is a string: `String`, `&str`, `&String`, `Box<str>`,
/// `Arc<str>`, `Rc<str>`, `Cow<str>` or `impl Into<String>`, also inside
/// `Option`.
pub(crate) fn is_string(ty: &Ty) -> bool {
    match ty.unwrap_option() {
        Ty::Path(name, args) if name == "String" => args.is_empty(),
        Ty::Path(name, args) if matches!(name.as_str(), "Box" | "Arc" | "Rc" | "Cow") => {
            matches!(args.as_slice(), [inner] if inner.is("str"))
        }
        Ty::Ref(inner) => inner.is("str") || inner.is("String"),
        Ty::Impl(bounds) => bounds.iter().any(|bound| {
            matches!(bound, Ty::Path(name, args)
                if name == "Into" && matches!(args.as_slice(), [inner] if inner.is("String")))
        }),
        _ => false,
    }
}

/// The enforced findings of the rules for in-memory sources of
/// `(crate, path, code)`, for the rules' tests.
pub(crate) fn enforced_in(sources: &[(&str, &str, &str)]) -> Vec<Finding> {
    enforced(&Facts::from_sources(sources))
}

/// The enforced findings of the rules for `facts`, without a glossary.
pub(crate) fn enforced(facts: &Facts) -> Vec<Finding> {
    run(facts, None)
        .into_iter()
        .filter(Finding::enforced)
        .collect()
}

/// Fails unless `findings` is empty, and shows what it holds.
pub(crate) fn assert_none(findings: &[Finding]) {
    let shown: Vec<String> = findings.iter().map(ToString::to_string).collect();
    assert!(
        findings.is_empty(),
        "expected no findings:\n{}",
        shown.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::{Exception, Facts, check, run};
    use crate::baseline;

    const FILE: &str = "crates/verona-mcp/src/authorization/transport.rs";
    const POST: &str = "impl StreamableHttpClient for Client {
        fn post_message(&self, session_id: Option<Arc<str>>) {}
    }";
    const SESSION: Exception = crate::rmcp_session_id("impl Client::fn post_message.session_id");

    #[test]
    fn the_rmcp_exception_only_covers_the_named_parameter() {
        for prefix in ["", "\n\n"] {
            let code = format!("{prefix}{POST}\nstruct Request {{ model: String }}");
            let facts = Facts::from_sources(&[("verona-mcp", FILE, &code)]);
            let findings = run(&facts, None);
            assert_eq!(findings.len(), 2, "{findings:?}");
            assert_eq!(findings[0].identity(), SESSION.identity);
            assert_eq!(findings[0].allowed, Some(SESSION.reason));
            let error = baseline::compare("R1", &findings, &baseline::Counts::new())
                .expect_err("the model binding must fail");
            assert!(error.contains("struct Request.model"), "{error}");
            assert!(!error.contains("session_id"), "{error}");
        }
    }

    #[test]
    fn removing_one_method_leaves_only_its_exception_stale() {
        let missing = crate::rmcp_session_id("impl Client::fn delete_session.session_id");
        let facts = Facts::from_sources(&[("verona-mcp", FILE, POST)]);
        let results = check(&facts, None, &[SESSION, missing]);
        assert_eq!(results.exception_errors.len(), 1, "{results:?}");
        let error = &results.exception_errors[0];
        assert!(error.contains(missing.identity.2), "{error}");
        assert!(error.contains(missing.reason), "{error}");
        assert!(error.contains("Remove the stale entry"), "{error}");
    }

    #[test]
    fn exception_counts_must_match_even_after_a_partial_removal() {
        let entry = Exception {
            identity: ("R7.env", "XDG_CONFIG_HOME", "verona-exec"),
            count: 2,
            reason: "two login shell probes",
        };
        for (uses, fix) in [
            (3, "Fix the extra findings"),
            (2, ""),
            (1, "Lower the count"),
            (0, "Remove the stale entry"),
        ] {
            let body = r#"pass("XDG_CONFIG_HOME");"#.repeat(uses);
            let facts = Facts::from_sources(&[
                (
                    "verona-exec",
                    "crates/verona-exec/src/login.rs",
                    &format!("fn probe() {{ {body} }}"),
                ),
                (
                    "verona-other",
                    "crates/verona-other/src/lib.rs",
                    r#"fn other() { pass("XDG_CONFIG_HOME"); }"#,
                ),
            ]);
            let results = check(&facts, None, &[entry]);
            let excused = results
                .findings
                .iter()
                .filter(|f| f.allowed == Some(entry.reason))
                .count();
            assert_eq!(excused, uses.min(entry.count), "{results:?}");
            if uses == entry.count {
                assert!(results.exception_errors.is_empty(), "{results:?}");
            } else {
                let error = results.exception_errors.join("\n");
                assert!(
                    error.contains("R7.env `XDG_CONFIG_HOME` in verona-exec"),
                    "{error}"
                );
                assert!(error.contains(entry.reason), "{error}");
                assert!(
                    error.contains(&format!("expected 2, found {uses}")),
                    "{error}"
                );
                assert!(error.contains(fix), "{error}");
            }
        }
    }

    #[test]
    fn malformed_exceptions_fail_even_when_the_binding_is_present() {
        let facts = Facts::from_sources(&[("verona-mcp", FILE, POST)]);
        let rejects = |exceptions: &[Exception], problem: &str| {
            let error = check(&facts, None, exceptions).exception_errors.join("\n");
            assert!(error.contains(SESSION.identity.2), "{error}");
            assert!(error.contains(problem), "{error}");
        };
        let zero = Exception {
            count: 0,
            ..SESSION
        };
        let blank = Exception {
            reason: " \t",
            ..SESSION
        };
        let repeated = Exception {
            reason: "again",
            ..SESSION
        };
        let measured = Exception {
            identity: ("~R5.type", FILE, SESSION.identity.2),
            ..SESSION
        };
        rejects(&[zero], "positive count");
        rejects(&[blank], "nonblank reason");
        rejects(&[SESSION, repeated], "duplicate");
        rejects(&[measured], "enforced rule");
    }
}
