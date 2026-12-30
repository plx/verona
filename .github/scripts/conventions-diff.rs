//! Check changes to conventions debt without building the workspace (#1033).

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "a repository tool links no Verona crate. It runs Git and reads the checkout that Bazel names"
)]

#[path = "../../crates/verona-core/tests/conventions/debt.rs"]
#[expect(
    dead_code,
    reason = "the comparison reads the rules of the checkout, not the ones compiled in"
)]
mod debt;

use debt::{Counts, Key};

const RULES: &str = "crates/verona-core/tests/conventions/conventions.rules";
use std::collections::BTreeSet;
use std::process::{Command, ExitCode};

/// Only annotations added by this change can explain a new key. The
/// ordinary shrink operation drops these comments along with other prose.
fn explained(
    base: &str,
    head: &str,
    before: &Counts,
    after: &Counts,
    base_rules: Result<String, String>,
    head_rules: &str,
) -> Result<BTreeSet<Key>, String> {
    let existing: BTreeSet<_> = base.lines().collect();
    let mut approved = BTreeSet::new();
    let mut moved = BTreeSet::new();
    for line in head.lines().filter(|line| !existing.contains(line)) {
        let fields: Vec<_> = line.split('\t').collect();
        if !matches!(fields[0], "# rename" | "# introduce") {
            continue;
        }
        let bad = || format!("Invalid baseline change annotation: {line}");
        let [kind, issue, reason, rule, subject, key, rest @ ..] = fields.as_slice() else {
            return Err(bad());
        };
        if !issue.strip_prefix('#').is_some_and(|n| {
            n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u64>().is_ok_and(|v| v > 0)
        }) || reason.trim().is_empty()
        {
            return Err(bad());
        }
        let new = (rule.to_string(), subject.to_string(), key.to_string());
        let count = after.get(&new).ok_or_else(bad)?;
        if before.contains_key(&new) || !approved.insert(new) {
            return Err(bad());
        }
        match (*kind, rest) {
            ("# rename", [old_subject, old_key]) => {
                let old = (
                    rule.to_string(),
                    old_subject.to_string(),
                    old_key.to_string(),
                );
                if after.contains_key(&old) || before.get(&old) != Some(count) || !moved.insert(old)
                {
                    return Err(format!(
                        "Rename must replace one key at the same count: {line}"
                    ));
                }
            }
            ("# introduce", []) => {
                let previous = base_rules.as_ref().map_err(Clone::clone)?;
                if !head_rules.lines().any(|code| code == *rule)
                    || previous.lines().any(|code| code == *rule)
                    || before.keys().any(|k| k.0 == *rule)
                {
                    return Err(format!(
                        "Only newly registered rules can introduce debt: {line}"
                    ));
                }
            }
            _ => return Err(bad()),
        }
        println!("Review {line}");
    }
    Ok(approved)
}

fn compare(
    base: &str,
    head: &str,
    base_rules: Result<String, String>,
    head_rules: &str,
) -> Result<(), String> {
    let read = |name: &str, text: &str| {
        debt::parse(text, debt::FAMILIES).map_err(|errors| format!("{name}: {}", errors.join("\n")))
    };
    let before = read("base", base)?;
    let after = read("working tree", head)?;
    if let Ok(previous) = &base_rules {
        let registered: BTreeSet<_> = head_rules.lines().collect();
        for rule in previous.lines() {
            if !registered.contains(rule) {
                return Err(format!(
                    "Keep {rule} in conventions.rules even at zero findings"
                ));
            }
        }
    }
    let explained = explained(base, head, &before, &after, base_rules, head_rules)?;
    let mut failed = false;
    let keys: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    for key @ (rule, subject, item) in keys {
        let old = before.get(key).copied().unwrap_or(0);
        let new = after.get(key).copied().unwrap_or(0);
        let change = match (old, new) {
            _ if old == new => continue,
            (0, _) if explained.contains(key) => "Addition for review",
            (0, _) => {
                failed = true;
                "Addition"
            }
            _ if new > old => {
                failed = true;
                "Increase"
            }
            _ => "Reduction",
        };
        println!("{change}: {rule}\t{subject}\t{item}\t{old} -> {new}");
    }
    if failed {
        return Err(
            "Fix added or increased findings. For renames and new rules, see the \
             baseline instructions in crates/verona-core/tests/conventions/main.rs."
                .into(),
        );
    }
    println!("No unexplained increase in conventions debt.");
    Ok(())
}

/// Pins the base, so that a moving branch cannot mix two revisions.
fn resolve(base: &str) -> Result<String, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{base}^{{commit}}"))
        .output()
        .map_err(|e| format!("Cannot run git rev-parse: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot resolve base '{base}'. Fetch its history first (git fetch origin main for origin/main)."
        ));
    }
    let commit = String::from_utf8(output.stdout).map_err(|e| format!("Invalid commit: {e}"))?;
    Ok(commit.trim().to_owned())
}

fn snapshot(commit: &str, path: &str) -> Result<String, String> {
    let output = Command::new("git")
        .args(["show", &format!("{commit}:{path}")])
        .output()
        .map_err(|e| format!("Cannot run git show: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Cannot read {path} at {commit}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("Invalid base {path}: {e}"))
}

fn run() -> Result<(), String> {
    // `bazel run` starts in its own directory and names the checkout here.
    if let Some(checkout) = std::env::var_os("BUILD_WORKSPACE_DIRECTORY") {
        std::env::set_current_dir(&checkout)
            .map_err(|e| format!("Cannot enter {checkout:?}: {e}"))?;
    }
    let base = std::env::args()
        .nth(1)
        .ok_or("usage: conventions-diff <base>")?;
    let commit = resolve(&base)?;
    let path = format!("crates/verona-core/{}", debt::FILE);
    let base = snapshot(&commit, &path)?;
    let head = std::fs::read_to_string(&path).map_err(|e| format!("Cannot read {path}: {e}"))?;
    // Older revisions have no registry. They can still be compared, but
    // cannot establish that a rule about to take on debt is new.
    let rules = snapshot(&commit, RULES);
    let head_rules =
        std::fs::read_to_string(RULES).map_err(|e| format!("Cannot read {RULES}: {e}"))?;
    compare(&base, &head, rules, &head_rules)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
