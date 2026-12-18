//! Translate common Claude tool declarations to Verona's exact tool names (#238, #744).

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
