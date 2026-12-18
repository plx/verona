//! The rules (#726) and what they report.
//!
//! Each rule is a module here. A rule reads the [`Facts`] that
//! [`crate::scan::file`] gathers from each parsed file, so its tests can run
//! it on in-memory sources ([`Facts::from_sources`]). A new rule adds a
//! module, calls it from [`run`], and adds its family to
//! [`crate::FAMILIES`] with a test in `main.rs`.

pub(crate) mod glossary;
pub(crate) mod r1;
pub(crate) mod r2;
pub(crate) mod r5;
pub(crate) mod r6;
pub(crate) mod r7;
pub(crate) mod r8;

use std::fmt;

use crate::scan::{Facts, Ty};

/// One violation of a rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    /// The rule's code, such as `R5.id`: the family, a dot and the rule.
    /// A code that starts with `~` is measured but never enforced.
    pub(crate) rule: &'static str,
    pub(crate) path: String,
    pub(crate) line: usize,
    /// Whether the finding is in test code. Only `R5.tempdir` reports test
    /// code, and it reports it as production code.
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

/// A rule code's family: the part before the first dot.
pub(crate) fn family(rule: &str) -> &str {
    rule.split_once('.').map_or(rule, |(family, _)| family)
}

/// Runs every rule on the workspace's facts. The glossary check runs only
/// when its table parsed. [`crate::ALLOWED`] entries mark the findings they
/// excuse; they stay in the list for the report.
pub(crate) fn run(facts: &Facts, table: Option<&[glossary::Row]>) -> Vec<Finding> {
    let mut out = Vec::new();
    r1::check(facts, table, &mut out);
    r2::check(facts, table, &mut out);
    r5::check(facts, &mut out);
    r6::check(facts, &mut out);
    r7::check(facts, &mut out);
    r8::check(facts, &mut out);
    if let Some(rows) = table {
        glossary::check(rows, facts, &mut out);
    }
    for finding in &mut out {
        finding.allowed = crate::ALLOWED
            .iter()
            .find(|(rule, subject, _)| *rule == finding.rule && *subject == finding.subject)
            .map(|(_, _, reason)| *reason);
    }
    out.sort_by(|a, b| (&a.path, a.line, a.rule).cmp(&(&b.path, b.line, b.rule)));
    out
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
