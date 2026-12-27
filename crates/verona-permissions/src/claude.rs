//! Imports Claude Code settings and skill tool allowances into Verona's rule model (#186, #744).
//!
//! Import is atomic. A list containing an unsupported selector, specifier or
//! exception yields diagnostics instead of an incomplete permission policy.

use std::fmt;
use verona_types::{
    BuiltinTool, ToolName,
    tool_name::{MCP_PREFIX, NAMESPACE_SEPARATOR},
};

use crate::rule::{ArgPattern, Effect, PathAnchor, PathPattern, Rule, ToolSelector};

// These groups are the one place that spells out which Verona tools a Claude
// tool or rule stands for.

/// The Verona tools behind Claude Code's `Edit` tool. `Edit` in a subagent's
/// `tools` or `disallowedTools` covers these. `apply_patch` makes the same
/// edits through Verona's other editing interface, which Claude Code lacks,
/// so disallowing `Edit` removes it too. `Write` remains a separate tool.
pub const EDIT_TOOLS: &[BuiltinTool] = &[
    BuiltinTool::Edit,
    BuiltinTool::MultiEdit,
    BuiltinTool::ApplyPatch,
];

/// The Verona tools that a Claude Code `Edit` permission rule covers, bare
/// or with a path, in settings arrays and in a command's or skill's
/// `allowed-tools`. Claude Code applies `Edit` rules to every built-in tool
/// that edits files, so the group adds `write` to [`EDIT_TOOLS`].
pub const EDIT_RULE_TOOLS: &[BuiltinTool] = &[
    BuiltinTool::Edit,
    BuiltinTool::MultiEdit,
    BuiltinTool::Write,
    BuiltinTool::ApplyPatch,
];

/// The Verona tools behind Claude Code's `Read` tool, which also returns
/// images. A bare `Read` rule, a `Read(path)` allow rule and `Read` in a
/// subagent's `tools` or `disallowedTools` cover these.
pub const READ_TOOLS: &[BuiltinTool] = &[BuiltinTool::Read, BuiltinTool::ViewImage];

/// The Verona tools that a Claude Code `Read(path)` ask rule covers. Claude
/// Code also asks before its search tools reach a matching path, so the
/// group adds `grep`, `glob` and `list` to [`READ_TOOLS`].
pub const READ_ASK_TOOLS: &[BuiltinTool] = &[
    BuiltinTool::Read,
    BuiltinTool::ViewImage,
    BuiltinTool::Grep,
    BuiltinTool::Glob,
    BuiltinTool::List,
];

/// Source of a Claude Code permissions array. It determines what a single
/// leading slash in a path specifier means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSource {
    /// Project, local, flag, or skill rules use the primary working directory.
    Workspace,
    /// User settings anchor single-slash paths under `~/.claude`.
    User,
}

/// One source rule that the importer could not represent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleDiagnostic {
    /// Index in the original source list, starting at zero.
    pub index: usize,
    /// The original rule, including its spelling and quotes.
    pub input: String,
    /// Why it could not be translated.
    pub reason: &'static str,
}

/// All unsupported entries in one effect's source list. No rules are applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    /// Effect of the list.
    pub effect: Effect,
    /// Diagnostics in input order.
    pub diagnostics: Vec<RuleDiagnostic>,
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (n, issue) in self.diagnostics.iter().enumerate() {
            if n > 0 {
                f.write_str("; ")?;
            }
            #[expect(
                clippy::use_debug,
                reason = "the input is the text of a settings file, and `Debug` quotes and escapes it"
            )]
            write!(
                f,
                "permissions.{}[{}] {:?}: {}",
                self.effect, issue.index, issue.input, issue.reason
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for ImportError {}

/// Translates a Claude `allow`, `ask` or `deny` list. Native paths use the
/// workspace and home supplied to Verona's matcher. Tool names name Verona's
/// actual registrations, such as `shell` for `Bash`. `Edit` and `Read` rules
/// cover the groups defined in this module.
///
/// # Errors
///
/// Returns every unsupported or malformed rule in this array. In particular,
/// negated path exceptions cannot be represented by additive Verona rules.
pub fn import_rules<'a>(
    effect: Effect,
    source: SettingsSource,
    inputs: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Rule>, ImportError> {
    import(effect, source, inputs, false)
}

fn import<'a>(
    effect: Effect,
    source: SettingsSource,
    inputs: impl IntoIterator<Item = &'a str>,
    native: bool,
) -> Result<Vec<Rule>, ImportError> {
    let mut rules = Vec::new();
    let mut diagnostics = Vec::new();
    for (index, input) in inputs.into_iter().enumerate() {
        let translated = match native_name(input) {
            Some(tool) if native => Ok(vec![Rule::new(effect, ToolSelector::name(tool.name()))]),
            _ => translate(effect, source, input),
        };
        match translated {
            Ok(converted) => rules.extend(converted),
            Err(reason) => diagnostics.push(RuleDiagnostic {
                index,
                input: input.into(),
                reason,
            }),
        }
    }
    if diagnostics.is_empty() {
        Ok(rules)
    } else {
        Err(ImportError {
            effect,
            diagnostics,
        })
    }
}

type Unsupported = &'static str;

fn translate(
    effect: Effect,
    source: SettingsSource,
    input: &str,
) -> Result<Vec<Rule>, Unsupported> {
    let raw = input.trim();
    let (name, spec) = if let Some((name, tail)) = raw.split_once('(') {
        let end = group_end(name, tail)?;
        if end + 1 != tail.len() {
            return Err("unexpected text after tool specifier");
        }
        let spec = &tail[..end];
        if spec.trim().is_empty() {
            return Err("empty tool specifier");
        }
        (name, Some(spec))
    } else {
        (raw, None)
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-*".contains(&c))
    {
        return Err("invalid tool name");
    }
    if ToolName::split_mcp(name).is_some() || name == "*" {
        if spec.is_some() {
            return Err("parameterized tool-name globs and MCP settings rules are unsupported");
        }
        return Ok(vec![Rule::new(effect, mcp_selector(effect, name)?)]);
    }
    let tools = rule_tools(name)
        .ok_or("no corresponding Verona built-in or supported tool-name pattern")?;
    let rule = |tool: &BuiltinTool, arg: Option<ArgPattern>| {
        let rule = Rule::new(effect, ToolSelector::name(tool.name()));
        match arg {
            Some(arg) => rule.with_arg(arg),
            None => rule,
        }
    };
    let Some(spec) = spec else {
        return Ok(tools.iter().map(|tool| rule(tool, None)).collect());
    };
    if name == "Bash" {
        let arg = if spec == "*" {
            None
        } else {
            Some(ArgPattern::command(shell_pattern(spec)?))
        };
        return Ok(tools.iter().map(|tool| rule(tool, arg.clone())).collect());
    }
    if !matches!(name, "Read" | "Edit") {
        return Err("path or parameter specifier is unsupported for this tool");
    }
    if name == "Read" && effect == Effect::Deny {
        return Err(
            "Read(path) denies also filter search results and attachments, which a Verona call rule cannot express",
        );
    }
    if spec == "*" {
        return Err("a file tool's (*) rule depends on Claude working-directory settings");
    }
    let paths = path_patterns(effect, source, spec)?;
    let tools = if name == "Read" && effect == Effect::Ask {
        READ_ASK_TOOLS
    } else {
        tools
    };
    Ok(tools
        .iter()
        .flat_map(|tool| {
            paths
                .iter()
                .map(|path| rule(tool, Some(ArgPattern::Path(path.clone()))))
        })
        .collect())
}

/// Maps the name of a Claude tool to the Verona tools that provide it, for
/// tool lists such as a subagent's `tools` and `disallowedTools`. A permission
/// rule can cover more, or have no translation; see [`rule_tools`].
#[must_use]
pub fn builtin_tools(name: &str) -> Option<&'static [BuiltinTool]> {
    Some(match name {
        "Bash" => &[BuiltinTool::Shell],
        "Read" => READ_TOOLS,
        "Edit" => EDIT_TOOLS,
        "MultiEdit" => &[BuiltinTool::MultiEdit],
        "Write" => &[BuiltinTool::Write],
        "Glob" => &[BuiltinTool::Glob],
        "Grep" => &[BuiltinTool::Grep],
        "Skill" => &[BuiltinTool::LoadSkill],
        "ToolSearch" => &[BuiltinTool::ToolSearch],
        _ => return None,
    })
}

/// Maps the tool name in a Claude permission rule to the Verona tools the
/// rule covers. Settings arrays and a command's or skill's `allowed-tools`
/// hold such rules. An `Edit` rule covers [`EDIT_RULE_TOOLS`]; other names
/// cover the tools that [`builtin_tools`] returns.
///
/// `Skill` and `ToolSearch` rules have no translation (#1383), so an import
/// reports them. A [`Rule`] can name `load_skill` instead. A deny rule for
/// `ToolSearch` makes Claude Code load every tool at the start. A Verona rule
/// for `tool_search` only blocks the search, and the tools stay out of reach.
#[must_use]
pub fn rule_tools(name: &str) -> Option<&'static [BuiltinTool]> {
    match name {
        "Edit" => Some(EDIT_RULE_TOOLS),
        "Skill" | "ToolSearch" => None,
        _ => builtin_tools(name),
    }
}

/// A Verona tool name that an Agent Skills manifest may list in place of a
/// Claude rule. It covers only the named tool.
fn native_name(input: &str) -> Option<BuiltinTool> {
    BuiltinTool::from_name(input).filter(|tool| {
        matches!(
            tool,
            BuiltinTool::Read
                | BuiltinTool::Write
                | BuiltinTool::Edit
                | BuiltinTool::MultiEdit
                | BuiltinTool::Grep
                | BuiltinTool::Glob
                | BuiltinTool::Shell
        )
    })
}

fn mcp_selector(effect: Effect, name: &str) -> Result<ToolSelector, Unsupported> {
    if (name == "*" || name.strip_prefix(MCP_PREFIX) == Some("*")) && effect != Effect::Allow {
        return Ok(ToolSelector::glob(name));
    }
    let (server, tool) =
        ToolName::split_mcp(name).ok_or("an allow glob must name one MCP server")?;
    let tool = tool.unwrap_or("*");
    if server.is_empty()
        || server.contains('*')
        || tool.is_empty()
        || tool.contains(NAMESPACE_SEPARATOR)
    {
        return Err("expected a literal MCP server and a tool name or wildcard");
    }
    let full = format!("{MCP_PREFIX}{server}{NAMESPACE_SEPARATOR}{tool}");
    Ok(if tool.contains('*') {
        ToolSelector::glob(full)
    } else {
        ToolSelector::name(full)
    })
}

/// Finds the end of the outer specifier, retaining literal parentheses in paths
/// and observing the shell's quote delimiters only inside Bash specifiers.
fn group_end(name: &str, tail: &str) -> Result<usize, Unsupported> {
    let mut depth = 0usize;
    let mut quote = None;
    let mut escape = false;
    for (index, ch) in tail.char_indices() {
        if name == "Bash" {
            if escape {
                escape = false;
                continue;
            }
            if ch == '\\' && quote != Some('\'') {
                escape = true;
                continue;
            }
            if let Some(active) = quote {
                if active == ch {
                    quote = None;
                }
                continue;
            }
            if matches!(ch, '\'' | '"') {
                quote = Some(ch);
                continue;
            }
        }
        match ch {
            '(' => depth += 1,
            ')' if depth == 0 => return Ok(index),
            ')' => depth -= 1,
            _ => {}
        }
    }
    Err("expected a closing parenthesis and balanced quoting")
}

fn shell_pattern(spec: &str) -> Result<String, Unsupported> {
    let trimmed = spec.trim();
    if trimmed.contains(['\r', '\n', '\0']) {
        return Err("multiline commands and NUL bytes are unsupported");
    }
    if let Some((field, value)) = trimmed.split_once(':')
        && (matches!(
            field.trim(),
            "command"
                | "timeout"
                | "description"
                | "run_in_background"
                | "dangerouslyDisableSandbox"
        ) || (field
            .trim()
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            && value != "*"))
    {
        return Err("a scalar parameter rule is not a shell command pattern");
    }
    let mut quote = None;
    let mut escape = false;
    for ch in trimmed.chars() {
        if ch == '*' && (quote.is_some() || escape) {
            return Err("quoted or escaped literal wildcards are unsupported");
        }
        if escape {
            escape = false;
        } else if ch == '\\' && quote != Some('\'') {
            escape = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
        }
    }
    let pattern = match trimmed.strip_suffix(":*") {
        Some("") => return Err("a command prefix is required before :*"),
        Some(prefix) if !prefix.ends_with('\\') => format!("{prefix} *"),
        _ => trimmed.to_owned(),
    };
    if verona_syntax::shell::command_pattern(&pattern).is_none() {
        return Err("expected a single simple shell command pattern with balanced quoting");
    }
    Ok(pattern)
}

fn path_patterns(
    effect: Effect,
    source: SettingsSource,
    spec: &str,
) -> Result<Vec<PathPattern>, Unsupported> {
    if spec.starts_with(['!', '#'])
        || spec.trim_end() != spec
        || spec.contains(['\\', '{', '}', '[', ']', '\0', '\n', '\r'])
    {
        return Err(
            "negation, comments, trailing spaces, escapes and extended paths are unsupported",
        );
    }
    let (anchor, mut prefix, path, unanchored) = if let Some(path) = spec.strip_prefix("//") {
        (PathAnchor::Absolute, "/", path, false)
    } else if let Some(path) = spec.strip_prefix("~/") {
        (PathAnchor::Home, "", path, false)
    } else if let Some(path) = spec.strip_prefix('/') {
        match source {
            SettingsSource::User => (PathAnchor::Home, ".claude/", path, false),
            SettingsSource::Workspace => (PathAnchor::Workspace, "", path, false),
        }
    } else if let Some(path) = spec.strip_prefix("./") {
        (PathAnchor::Workspace, "", path, false)
    } else {
        (PathAnchor::Workspace, "", spec, true)
    };
    if path.contains(':')
        || path
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || (part.contains("**") && part != "**"))
    {
        return Err("unsupported path component or scalar parameter specifier");
    }
    if unanchored
        && (!path.contains('/')
            || (effect != Effect::Allow
                && path.strip_suffix("/**").is_some_and(|p| !p.contains('/'))))
    {
        prefix = "**/";
    }
    let base = format!("{prefix}{}", path.strip_suffix("/**").unwrap_or(path));
    Ok(vec![
        PathPattern {
            anchor,
            glob: base.clone(),
        },
        PathPattern {
            anchor,
            glob: format!("{base}/**"),
        },
    ])
}

/// Parses the space- or comma-separated form of a skill's `allowed-tools`
/// field. Quotes, whitespace and commas inside a specifier remain part of it.
/// Bare native names such as `read` and `grep` in Agent Skills manifests are
/// also accepted, and each covers only the named tool. For a Claude YAML
/// list, pass its strings to [`import_rules`].
///
/// # Errors
///
/// An unbalanced group or quote, or any unsupported rule, rejects the list.
pub fn skill_allowances(input: &str) -> Result<Vec<Rule>, ImportError> {
    let mut pieces = Vec::new();
    let delimiter = |c: char| c.is_whitespace() || c == ',';
    let mut rest = input.trim_start_matches(delimiter);
    while !rest.is_empty() {
        let end = rest
            .find(|c| delimiter(c) || c == '(')
            .unwrap_or(rest.len());
        let end = if rest[end..].starts_with('(') {
            let tail = &rest[end + 1..];
            match group_end(&rest[..end], tail) {
                Ok(close) => {
                    let after = end + close + 2;
                    after + rest[after..].find(delimiter).unwrap_or(rest.len() - after)
                }
                Err(_) => rest.len(),
            }
        } else {
            end
        };
        pieces.push(&rest[..end]);
        rest = rest[end..].trim_start_matches(delimiter);
    }
    import(Effect::Allow, SettingsSource::Workspace, pieces, true)
}
