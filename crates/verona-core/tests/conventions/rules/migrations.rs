//! R5 migration ledger (#1034). A definition stays only for a checked use
//! of that path with the same retirement issue, or an exact public
//! compatibility exception. Both rules apply to test code too.
//!
//! The subject is the file. R5.retire keys a public path, its replacement
//! and its issue. R5.migration catches invalid entries and cannot be excused.

use std::collections::BTreeSet;

use crate::scan::{
    Facts,
    ledger::{Entry, Kind},
};

use super::Finding;

fn problem(entry: &Entry, message: &str, hint: &str) -> Finding {
    Finding {
        rule: "R5.migration",
        path: entry.path.clone(),
        line: entry.line,
        test: false,
        subject: entry.path.clone(),
        key: message.to_owned(),
        message: message.to_owned(),
        hint: hint.to_owned(),
        allowed: None,
    }
}

fn refers_to(paths: &BTreeSet<String>, name: &str) -> bool {
    paths
        .iter()
        .any(|p| p == name || p.strip_prefix(name).is_some_and(|s| s.starts_with("::")))
}

pub(super) fn check(facts: &Facts, out: &mut Vec<Finding>) {
    let definitions: Vec<_> = facts
        .migrations
        .iter()
        .filter_map(|entry| match &entry.kind {
            Kind::Definition {
                old,
                replacement,
                issue,
            } => Some((entry, old, replacement, issue)),
            Kind::Expectation { .. } | Kind::Invalid(_) => None,
        })
        .collect();
    let mut live = BTreeSet::new();
    for entry in &facts.migrations {
        match &entry.kind {
            Kind::Definition { .. } => {}
            Kind::Invalid(hint) => out.push(problem(entry, "invalid migration entry", hint)),
            Kind::Expectation {
                issue,
                association,
                paths,
            } => {
                let mut found = Vec::new();
                let mut unresolved = false;
                let mut competing = false;
                for (_, old, _, number) in &definitions {
                    let exact = refers_to(paths, old);
                    if *number != issue || association.as_ref().is_some_and(|a| a != *old) {
                        // A different deprecated path could fulfil the
                        // expectation even if the short name is local.
                        competing |= exact;
                        continue;
                    }
                    let short = refers_to(paths, old.rsplit("::").next().unwrap());
                    if exact || (short && association.is_some()) {
                        found.push(*old);
                    } else if short {
                        unresolved = true;
                    }
                }
                let target = association.as_deref().unwrap_or("deprecated item");
                match found.as_slice() {
                    [old] if !unresolved && !competing => {
                        live.insert((*old, *issue));
                    }
                    [] if !unresolved => out.push(problem(
                        entry,
                        &format!("orphan expectation for {target} #{issue}"),
                        "remove the expectation or match the staged path and issue used here",
                    )),
                    _ => out.push(problem(
                        entry,
                        &format!("ambiguous use of {target} #{issue}"),
                        "isolate one old path and qualify it or use reason = \"#N old_crate::module::Item\"",
                    )),
                }
            }
        }
    }
    for (entry, old, replacement, issue) in definitions {
        if !live.contains(&(old, *issue)) {
            let mut finding = problem(
                entry,
                &format!("no remaining use of {old} #{issue}"),
                &format!("delete the old path and use {replacement}"),
            );
            finding.rule = "R5.retire";
            finding.key = format!("{old} -> {replacement} #{issue}");
            out.push(finding);
        }
    }
}

#[cfg(test)]
mod tests;
