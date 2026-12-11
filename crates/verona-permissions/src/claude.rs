//! Imports Claude Code settings and skill tool allowances into Verona's rule model (#186).
//!
//! Import is atomic. A list containing an unsupported selector, specifier or
//! exception yields diagnostics instead of an incomplete permission policy.

use std::fmt;

use crate::rule::{ArgPattern, Effect, PathAnchor, PathPattern, Rule, ToolSelector};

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
/// actual registrations, such as `shell` for `Bash`.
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
    let mut rules = Vec::new();
    let mut diagnostics = Vec::new();
    for (index, input) in inputs.into_iter().enumerate() {
        match translate(effect, source, input) {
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
    if name.starts_with("mcp__") || name == "*" {
        if spec.is_some() {
            return Err("parameterized tool-name globs and MCP settings rules are unsupported");
        }
        return Ok(vec![Rule::new(effect, mcp_selector(effect, name)?)]);
    }
    let tool = builtin_name(name)
        .ok_or("no corresponding Verona built-in or supported tool-name pattern")?;
    let bare = || Rule::new(effect, ToolSelector::name(tool));
    let Some(spec) = spec else {
        return Ok(vec![bare()]);
    };
    if name == "Bash" {
        if spec == "*" {
            return Ok(vec![bare()]);
        }
        let pattern = shell_pattern(spec)?;
        return Ok(vec![bare().with_arg(ArgPattern::command(pattern))]);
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
    let names: &[&str] = match (name, effect) {
        ("Edit", _) => &["edit", "multi_edit", "write", "apply_patch"],
        ("Read", Effect::Ask) => &["read", "grep", "glob", "list"],
        _ => &["read"],
    };
    Ok(names
        .iter()
        .flat_map(|name| {
            paths.iter().map(move |path| {
                Rule::new(effect, ToolSelector::name(*name))
                    .with_arg(ArgPattern::Path(path.clone()))
            })
        })
        .collect())
}

/// Maps a Claude file or shell tool name to its Verona registration.
#[must_use]
pub fn builtin_name(name: &str) -> Option<&'static str> {
    match name {
        "Bash" => Some("shell"),
        "Read" => Some("read"),
        "Edit" => Some("edit"),
        "MultiEdit" => Some("multi_edit"),
        "Write" => Some("write"),
        "Glob" => Some("glob"),
        "Grep" => Some("grep"),
        _ => None,
    }
}

fn mcp_selector(effect: Effect, name: &str) -> Result<ToolSelector, Unsupported> {
    if matches!(name, "*" | "mcp__*") && effect != Effect::Allow {
        return Ok(ToolSelector::glob(name));
    }
    let qualified = name
        .strip_prefix("mcp__")
        .ok_or("an allow glob must name one MCP server")?;
    let (server, tool) = qualified.split_once("__").unwrap_or((qualified, "*"));
    if server.is_empty() || server.contains('*') || tool.is_empty() || tool.contains("__") {
        return Err("expected a literal MCP server and a tool name or wildcard");
    }
    let full = format!("mcp__{server}__{tool}");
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
/// also accepted. For a Claude YAML list, pass its strings to [`import_rules`].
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
        pieces.push(match &rest[..end] {
            "read" => "Read",
            "write" => "Write",
            "edit" => "Edit",
            "multi_edit" => "MultiEdit",
            "grep" => "Grep",
            "glob" => "Glob",
            "shell" => "Bash",
            tool => tool,
        });
        rest = rest[end..].trim_start_matches(delimiter);
    }
    import_rules(Effect::Allow, SettingsSource::Workspace, pieces)
}
