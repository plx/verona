//! Translate common Claude tool declarations to Verona's exact tool names (#238, #744, #1328, #1383),
//! and spot a misspelled limit (#1234, #1275).

use super::{ClaudeImportError, Sources};
use std::collections::BTreeSet;
use verona_permissions::claude;
use verona_types::{BuiltinTool, ToolName, tool_name::NAMESPACE_SEPARATOR};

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
                // Claude Code removes the whole tool for such an entry. The
                // author may mean one skill, so this file is refused (#1383).
                if denied && matches!(name, "Skill" | "ToolSearch") {
                    return Err(ClaudeImportError::DeniedTool(rule.to_owned()));
                }
                if !denied {
                    warnings.insert(format!("{field}: skipped qualified {name} allowance"));
                    continue;
                }
            }
            if let Some((_, local)) = ToolName::split_mcp(name) {
                if let Some(prefix) = name
                    .strip_suffix('*')
                    .filter(|p| p.ends_with(NAMESPACE_SEPARATOR) && !p.contains('*'))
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
                    if local.is_some() {
                        result.insert(name.to_owned());
                    } else {
                        let prefix = format!("{name}{NAMESPACE_SEPARATOR}");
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
                result.extend(
                    [
                        BuiltinTool::ChildSpawn,
                        BuiltinTool::ChildSend,
                        BuiltinTool::ChildWait,
                    ]
                    .map(|tool| tool.name().to_owned()),
                );
            } else if let Some(tools) = group(name) {
                result.extend(tools.iter().map(|tool| tool.name().to_owned()));
            } else if denied && sources.engine_tools.contains(name) {
                result.insert(name.to_owned());
            } else if denied {
                return Err(ClaudeImportError::DeniedTool(name.to_owned()));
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

/// Which of the `limits` an unrecognized field could be meant as.
///
/// Skipping such a field could drop a restriction that the file's author
/// intended. Ignoring case and punctuation, it is any field that is one typo
/// away from a limit, such as `maxTurn` or `tolls`, or that mentions a tool,
/// such as `tool`, `allowed-tools` or `denied_tools`. A mention that starts
/// with `d` means the deny list and any other the allow list. A command has no
/// allow list that limits it, so there only a mention of the deny list counts.
///
/// No field that Claude Code documented on 23 December 2026 and that the
/// importer ignores is like that.
pub(super) fn misspelled_limit(field: &str, limits: &[&'static str]) -> Option<&'static str> {
    let word = letters(field);
    let typo = |limit: &&str| one_typo(word.as_bytes(), letters(limit).as_bytes());
    limits.iter().copied().find(typo).or_else(|| {
        // `denied_tools`, `deny-tools` and `dissalowdTools` mean the deny list.
        let meant = if word.starts_with('d') {
            "disallowedtools"
        } else {
            "tools"
        };
        let mentioned = |limit: &&str| word.contains("tool") && letters(limit) == meant;
        limits.iter().copied().find(mentioned)
    })
}

/// A field name without its case and punctuation.
fn letters(field: &str) -> String {
    field
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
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
