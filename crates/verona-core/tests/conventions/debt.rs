//! Baseline format shared with the standalone Git comparison (#1033).

use std::collections::BTreeMap;

/// The enforced rule families. Each has a test in main.rs, and every baseline
/// line belongs to one. R0 has no baseline, so it is not here.
pub(crate) const FAMILIES: &[&str] = &[
    "R1", "R2", "R5", "R6", "R7", "R8", "R9", "R10", "R11", "R12", "R13", "R14", "glossary",
];

/// Every enforced code, including rules that have no remaining debt.
pub(crate) const RULES: &str = include_str!("conventions.rules");

/// The baseline, from `verona-core`'s manifest directory.
pub(crate) const FILE: &str = "tests/conventions/conventions.baseline";

/// A line's rule, subject and key.
pub(crate) type Key = (String, String, String);

/// How many findings each key has.
pub(crate) type Counts = BTreeMap<Key, usize>;

/// A rule code's family: the part before the first dot.
pub(crate) fn family(rule: &str) -> &str {
    rule.split_once('.').map_or(rule, |(family, _)| family)
}

/// Reads the baseline. Every line must name a rule of one of `families`.
pub(crate) fn parse(text: &str, families: &[&str]) -> Result<Counts, Vec<String>> {
    let mut counts = Counts::new();
    let mut errors = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let at = format!("{FILE}:{}", index + 1);
        let fields: Vec<&str> = line.split('\t').collect();
        let [rule, subject, key, count] = fields[..] else {
            errors.push(format!("{at}: a line has four fields separated by tabs"));
            continue;
        };
        if subject.trim().is_empty() || key.trim().is_empty() {
            errors.push(format!("{at}: the subject and key must be nonblank"));
            continue;
        }
        if !families.contains(&family(rule)) {
            errors.push(format!(
                "{at}: `{rule}` is not a rule of an enforced family ({})",
                families.join(", ")
            ));
            continue;
        }
        let Some(count) = count.parse::<usize>().ok().filter(|&c| c > 0) else {
            errors.push(format!(
                "{at}: the count `{count}` is not a positive number"
            ));
            continue;
        };
        let key = (rule.to_owned(), subject.to_owned(), key.to_owned());
        if counts.insert(key, count).is_some() {
            errors.push(format!("{at}: the line repeats an earlier one"));
        }
    }
    if errors.is_empty() {
        Ok(counts)
    } else {
        Err(errors)
    }
}
