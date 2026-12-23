//! Translate common Claude tool declarations to Verona's exact tool names (#238, #744, #1328),
//! and spot a misspelled tool limit (#1234).

use super::{ClaudeImportError, Sources};
use std::collections::BTreeSet;
use verona_permissions::claude;

pub(super) fn names(
    field: &'static str,
    raw: &[String],
    sources: &Sources,
    warnings: &mut BTreeSet<String>,
) -> Result<BTreeSet<String>, ClaudeImportError> {
    let mut result = BTreeSet::new();
    for line in raw {
        // Delimit rules only at top level. A shell command or file specifier can contain spaces.
        let mut depth = 0_i32;
        let parts = line.split(|c: char| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth == 0 && (c.is_whitespace() || c == ',')
        });
        for rule in parts.filter(|s| !s.is_empty()) {
            let (name, qualifier) = rule
                .split_once('(')
                .map_or((rule, None), |(n, q)| (n, Some(q)));
            let denied = field == "disallowedTools";
            if let Some(qualifier) = qualifier {
                if !qualifier.ends_with(')') {
                    return Err(ClaudeImportError::Field(field));
                }
                if !denied {
                    warnings.insert(format!("{field}: skipped qualified {name} allowance"));
                    continue;
                }
            }
            if let Some(qualified) = name.strip_prefix("mcp__") {
                if let Some(prefix) = name
                    .strip_suffix('*')
                    .filter(|p| p.ends_with("__") && !p.contains('*'))
                {
                    result.extend(
                        sources
                            .tools
                            .iter()
                            .filter(|tool| tool.starts_with(prefix))
                            .cloned(),
                    );
                    continue;
                }
                if !name.contains('*') {
                    if qualified.contains("__") {
                        result.insert(name.to_owned());
                    } else {
                        let prefix = format!("{name}__");
                        result.extend(
                            sources
                                .tools
                                .iter()
                                .filter(|tool| tool.starts_with(&prefix))
                                .cloned(),
                        );
                    }
                    continue;
                }
            }
            // A command's `allowed-tools` holds permission rules, which can
            // cover more tools than a subagent's `tools` and `disallowedTools`.
            let group = if field == "allowed-tools" {
                claude::rule_tools
            } else {
                claude::builtin_tools
            };
            if name == "Agent" || name == "Task" {
                result.extend(["child_spawn", "child_send", "child_wait"].map(str::to_owned));
            } else if let Some(tools) = group(name) {
                result.extend(tools.iter().map(|tool| (*tool).to_owned()));
            } else if denied && sources.engine_tools.contains(name) {
                result.insert(name.to_owned());
            } else if denied {
                return Err(ClaudeImportError::Unsupported(format!("{field}: {name}")));
            } else {
                warnings.insert(format!("{field}: unknown tool {name}"));
            }
        }
        if depth != 0 {
            return Err(ClaudeImportError::Field(field));
        }
    }
    Ok(result)
}

/// The tool limit that an unrecognized agent field could be meant as.
///
/// Skipping such a field could offer the child more tools than the file's
/// author intended. Ignoring case and punctuation, it is any field that
/// mentions a tool, such as `tool`, `allowed-tools` or `denied_tools`, or is
/// one typo away from a limit, such as `tolls`. Claude Code documented no
/// other field like that on 22 December 2026.
pub(super) fn misspelled_limit(field: &str) -> Option<&'static str> {
    let word: String = field
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let near = |limit: &str| one_typo(word.as_bytes(), limit.as_bytes());
    if near("tools") {
        Some("tools")
    } else if near("disallowedtools") {
        Some("disallowedTools")
    } else if word.contains("tool") {
        // `denied_tools`, `deny-tools` and `dissalowdTools` mean the deny list.
        Some(if word.starts_with('d') {
            "disallowedTools"
        } else {
            "tools"
        })
    } else {
        None
    }
}

/// Whether the words are equal, or differ by one added, missing or wrong
/// letter or by two neighbors in the wrong order.
fn one_typo(a: &[u8], b: &[u8]) -> bool {
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    match (&a[..a.len() - end], &b[..b.len() - end]) {
        ([] | [_], [] | [_]) => true,
        ([a, b], [c, d]) => a == d && b == c,
        _ => false,
    }
}
