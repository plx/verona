//! The ratchet (#726): known debt, which may only shrink.
//!
//! `conventions.baseline`, next to this file, lists the findings that
//! predate their rule. Each line holds four fields separated by tabs: the
//! rule, the subject, the key and a count. A line that starts with `#` is a
//! comment. Keys have no line numbers, so moving code does not change the
//! file.
//!
//! - A finding beyond its line's count fails, and so does a line whose count
//!   is higher than what the code still has. The file shrinks as the debt is
//!   paid.
//! - With `VERONA_UPDATE_CONVENTIONS_BASELINE=1`, the test rewrites the file:
//!   each line drops to the current count, and a line with nothing left
//!   goes. It never adds a line or raises a count, so new debt enters only by
//!   a hand edit that review sees. Only when the file is missing does it
//!   record every finding.

use std::fmt::Write as _;

pub(crate) use crate::debt::{Counts, FILE, parse};
use crate::rules::{Finding, family};

/// Set to rewrite the baseline.
pub(crate) const UPDATE_ENV: &str = "VERONA_UPDATE_CONVENTIONS_BASELINE";

const HEADER: &str = "\
# Known convention debt, which may only shrink. The rules and how to update
# this file are in the docs of crates/verona-core/tests/conventions/main.rs.
# Columns, separated by tabs: rule, subject, key, count.
";

/// Writes the baseline, sorted, with its header.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
pub(crate) fn render(counts: &Counts) -> String {
    let mut text = HEADER.to_owned();
    for ((rule, subject, key), count) in counts {
        let _ = writeln!(text, "{rule}\t{subject}\t{key}\t{count}");
    }
    text
}

/// Counts the enforced findings of `families`.
pub(crate) fn current(findings: &[Finding], families: &[&str]) -> Counts {
    let mut counts = Counts::new();
    for finding in findings
        .iter()
        .filter(|f| f.enforced() && families.contains(&f.family()))
    {
        let (rule, subject, key) = finding.identity();
        *counts
            .entry((rule.to_owned(), subject.to_owned(), key.to_owned()))
            .or_default() += 1;
    }
    counts
}

/// The baseline after an update: each line drops to the current count,
/// and none is added. With no baseline, every finding is recorded.
pub(crate) fn shrink(current: &Counts, old: Option<&Counts>) -> Counts {
    let Some(old) = old else {
        return current.clone();
    };
    old.iter()
        .filter_map(|(key, &known)| {
            let now = current.get(key).copied().unwrap_or(0).min(known);
            (now > 0).then(|| (key.clone(), now))
        })
        .collect()
}

/// Compares one family's enforced findings with the baseline. The error
/// lists each new finding with its fix, then each line to lower or remove.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
pub(crate) fn compare(family: &str, findings: &[Finding], baseline: &Counts) -> Result<(), String> {
    let current = current(findings, &[family]);
    let mut new = String::new();
    for (key, &count) in &current {
        let known = baseline.get(key).copied().unwrap_or(0);
        if count <= known {
            continue;
        }
        let (rule, subject, item) = key;
        let _ = writeln!(
            new,
            "{rule} `{subject}` in {item}: {count} found, {known} in the baseline"
        );
        for finding in findings
            .iter()
            .filter(|f| f.enforced() && f.identity() == (rule, subject, item))
        {
            let _ = writeln!(new, "  {}", finding.to_string().replace('\n', "\n  "));
        }
    }
    let mut paid = String::new();
    for (key @ (rule, subject, item), &known) in baseline {
        if self::family(rule) != family {
            continue;
        }
        let now = current.get(key).copied().unwrap_or(0);
        if now < known {
            let _ = writeln!(paid, "  {rule}\t{subject}\t{item}\t{known} (now {now})");
        }
    }
    let mut message = String::new();
    if !new.is_empty() {
        let _ = write!(
            message,
            "new {family} findings. Follow the fixes below. The baseline only shrinks. \
             See tests/conventions/main.rs for each rule's scope.\n{new}"
        );
    }
    if !paid.is_empty() {
        let _ = write!(
            message,
            "{family} debt was paid down. Lower or remove these lines in {FILE}, or rerun with \
             {UPDATE_ENV}=1:\n{paid}"
        );
    }
    if message.is_empty() {
        Ok(())
    } else {
        Err(message)
    }
}

#[cfg(test)]
mod tests {
    use super::{Counts, compare, current, parse, render, shrink};
    use crate::rules::Finding;

    fn finding(rule: &'static str, subject: &str, key: &str) -> Finding {
        Finding {
            rule,
            path: "crates/verona-a/src/lib.rs".to_owned(),
            line: 1,
            test: false,
            subject: subject.to_owned(),
            key: key.to_owned(),
            message: "message".to_owned(),
            hint: "hint".to_owned(),
            allowed: None,
        }
    }

    fn counts(entries: &[(&str, &str, &str, usize)]) -> Counts {
        entries
            .iter()
            .map(|&(r, s, k, c)| ((r.to_owned(), s.to_owned(), k.to_owned()), c))
            .collect()
    }

    #[test]
    fn a_new_finding_fails_and_a_known_one_passes() {
        let findings = [
            finding("R5.id", "ModelId", "verona-a"),
            finding("R5.id", "ModelId", "verona-b"),
        ];
        let known = counts(&[
            ("R5.id", "ModelId", "verona-a", 1),
            ("R5.id", "ModelId", "verona-b", 1),
        ]);
        assert_eq!(compare("R5", &findings, &known), Ok(()));

        let partly = counts(&[("R5.id", "ModelId", "verona-a", 1)]);
        let error = compare("R5", &findings, &partly).expect_err("a new finding fails");
        assert!(error.starts_with("new R5 findings."), "{error}");
        assert!(error.contains("R5.id `ModelId` in verona-b: 1 found, 0 in the baseline"));
        assert!(error.contains("  R5.id crates/verona-a/src/lib.rs:1: message\n      fix: hint"));
        assert!(!error.contains("in verona-a:"), "{error}");
    }

    #[test]
    fn a_line_with_less_debt_left_fails_until_it_is_lowered() {
        let findings = [finding("R7.env", "VERONA_LOG", "verona-a")];
        let known = counts(&[
            ("R7.env", "VERONA_LOG", "verona-a", 2),
            ("R7.env", "VERONA_HOME", "verona-a", 1),
            ("R5.id", "ModelId", "verona-a", 1),
        ]);
        let error = compare("R7", &findings, &known).expect_err("paid debt fails");
        assert!(error.starts_with("R7 debt was paid down."), "{error}");
        assert!(error.contains("R7.env\tVERONA_LOG\tverona-a\t2 (now 1)"));
        assert!(error.contains("R7.env\tVERONA_HOME\tverona-a\t1 (now 0)"));
        assert!(!error.contains("ModelId"), "{error}");
    }

    #[test]
    fn findings_that_are_not_enforced_are_not_counted() {
        let mut in_test = finding("R7.env", "VERONA_LOG", "verona-a");
        in_test.test = true;
        let mut allowed = finding("R7.env", "XDG_CONFIG_HOME", "verona-a");
        allowed.allowed = Some("reason");
        let measured = finding("~R5.type", "Settings", "verona-a");
        assert_eq!(
            current(&[in_test, allowed, measured], &["R5", "R7"]),
            Counts::new()
        );
    }

    #[test]
    fn an_update_only_removes_debt_unless_there_is_no_baseline() {
        let now = counts(&[
            ("R5.id", "ModelId", "verona-a", 1),
            ("R7.env", "VERONA_LOG", "verona-a", 3),
            ("R7.env", "VERONA_NEW", "verona-a", 1),
        ]);
        let old = counts(&[
            ("R5.id", "ModelId", "verona-a", 2),
            ("R5.id", "ProviderId", "verona-a", 1),
            ("R7.env", "VERONA_LOG", "verona-a", 2),
        ]);
        assert_eq!(
            shrink(&now, Some(&old)),
            counts(&[
                ("R5.id", "ModelId", "verona-a", 1),
                ("R7.env", "VERONA_LOG", "verona-a", 2),
            ])
        );
        assert_eq!(shrink(&now, None), now);
    }

    #[test]
    fn the_file_round_trips_and_rejects_malformed_lines() {
        let known = counts(&[
            (
                "R5.tempdir",
                "crates/a/src/b.rs",
                "mod tests::struct TempDir",
                1,
            ),
            ("R7.file", ".git", "verona-a", 5),
        ]);
        let text = render(&known);
        assert!(text.starts_with("# Known convention debt"));
        assert_eq!(parse(&text, &["R5", "R7"]), Ok(known));

        for bad in [
            "R5.id\tModelId\tverona-a",
            "R5.id\tModelId\tverona-a\tmany",
            "R5.id\tModelId\tverona-a\t0",
            "R9.x\tModelId\tverona-a\t1",
            "~R5.type\tSettings\tverona-a\t1",
            "R5.id\tModelId\tverona-a\t1\nR5.id\tModelId\tverona-a\t1",
        ] {
            let errors = parse(bad, &["R5", "R7"]).expect_err(bad);
            assert!(
                errors[0].starts_with("tests/conventions/conventions.baseline:"),
                "{errors:?}"
            );
        }
    }
}
