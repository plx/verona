//! Discover other harnesses' instruction, skill and MCP paths (#171).
//!
//! Paths are reported in user-to-project order. A disabled layout is still
//! identified so a diagnostic can explain its absence from the session.
//! Discovery only examines filesystem metadata. Skill loading and MCP
//! server configuration have their own consumers.

use std::{env, fs, io::ErrorKind, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{InstructionScope, SearchPlan};

/// One independently selectable compatibility source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    /// Claude Code's project and user layout.
    Claude,
    /// Codex's project and user configuration directories.
    Codex,
    /// The shared `.agents` layout.
    Agents,
}

/// Controls the external sources recognized by Verona.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessSources {
    /// Enable Claude Code files.
    pub claude: bool,
    /// Enable Codex files.
    pub codex: bool,
    /// Enable shared `.agents` skill directories.
    pub agents: bool,
}

impl Default for HarnessSources {
    fn default() -> Self {
        Self {
            claude: true,
            codex: true,
            agents: true,
        }
    }
}

impl HarnessSources {
    const fn enabled(self, source: Harness) -> bool {
        match source {
            Harness::Claude => self.claude,
            Harness::Codex => self.codex,
            Harness::Agents => self.agents,
        }
    }
}

/// Host-supplied locations. The default has no user-level sources.
///
/// The host resolves the user's home directory and passes it in; this crate
/// never reads `HOME` itself.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HarnessHomes {
    /// The user's home directory. It contains `.claude.json` and
    /// `.agents/skills`, and a leading `~` in an `@` import expands to it.
    pub home: Option<PathBuf>,
    /// Claude's user configuration directory, ordinarily `~/.claude`.
    pub claude: Option<PathBuf>,
    /// Claude state file containing user and per-project MCP declarations.
    pub claude_state: Option<PathBuf>,
    /// Codex's user configuration directory, ordinarily `~/.codex`.
    pub codex: Option<PathBuf>,
}

impl HarnessHomes {
    /// Use the conventional directories below an explicit home. This does
    /// not consult the process environment.
    #[must_use]
    pub fn under(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        Self {
            claude: Some(home.join(".claude")),
            claude_state: Some(home.join(".claude.json")),
            codex: Some(home.join(".codex")),
            home: Some(home),
        }
    }

    /// Use the conventional directories below `home`, the user's home
    /// directory as the host resolved it, then apply the optional
    /// `CLAUDE_CONFIG_DIR` and `CODEX_HOME` directory overrides from the
    /// process environment. With no home, only the overrides are set.
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "#752 removes from_env: the caller passes in the CLAUDE_CONFIG_DIR and CODEX_HOME overrides"
    )]
    pub fn from_env(home: Option<PathBuf>) -> Self {
        let mut homes = home.map_or_default(Self::under);
        if let Some(path) = env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            homes.claude_state = Some(path.join(".claude.json"));
            homes.claude = Some(path);
        }
        if let Some(path) = env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            homes.codex = Some(path);
        }
        homes
    }
}

/// What a discovered path can supply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    /// An instruction document for the prompt.
    Instruction,
    /// A directory containing skill packages.
    SkillDirectory,
    /// A configuration file that can declare MCP servers. Discovery does
    /// not read credentials or launch servers.
    McpConfig,
}

/// One existing or unreadable path in a recognized layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayoutPath {
    /// Source controlling this path.
    pub source: Harness,
    /// Expected content.
    pub kind: LayoutKind,
    /// Host user or project scope.
    pub scope: InstructionScope,
    /// Location as discovered, before following symlinks.
    pub path: PathBuf,
    /// Whether this source is enabled.
    pub enabled: bool,
    /// Reason a present path cannot supply this kind of content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Paths recognized in a user and project hierarchy, in precedence order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LayoutReport {
    /// Both enabled and disabled paths. Missing paths are omitted.
    pub paths: Vec<LayoutPath>,
}

impl LayoutReport {
    /// The available, enabled skill directories, from user scope to closest
    /// project directory. Each path retains its own scope so consumers can
    /// validate symlinks against the applicable boundary.
    pub fn skill_dirs(&self) -> impl Iterator<Item = &LayoutPath> {
        self.paths.iter().filter(|item| {
            item.kind == LayoutKind::SkillDirectory && item.enabled && item.error.is_none()
        })
    }

    fn probe(
        &mut self,
        source: Harness,
        kind: LayoutKind,
        scope: InstructionScope,
        path: PathBuf,
        settings: HarnessSources,
    ) {
        let error = match fs::metadata(&path) {
            Ok(meta)
                if (kind == LayoutKind::SkillDirectory && meta.is_dir())
                    || (kind != LayoutKind::SkillDirectory && meta.is_file()) =>
            {
                None
            }
            Ok(_) => Some(
                if kind == LayoutKind::SkillDirectory {
                    "not a directory"
                } else {
                    "not a regular file"
                }
                .into(),
            ),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if fs::symlink_metadata(&path).is_err() {
                    return;
                }
                Some("dangling symbolic link".into())
            }
            Err(err) => Some(err.to_string()),
        };
        self.paths.push(LayoutPath {
            source,
            kind,
            scope,
            path,
            enabled: settings.enabled(source),
            error,
        });
    }
}

impl SearchPlan {
    /// List compatibility resources present in the configured user locations
    /// and along the project root-to-working-directory chain.
    #[must_use]
    pub fn harness_layouts(&self, homes: &HarnessHomes, settings: HarnessSources) -> LayoutReport {
        use Harness::{Agents, Claude, Codex};
        use InstructionScope::{Project, User};
        use LayoutKind::{Instruction, McpConfig, SkillDirectory};

        let mut report = LayoutReport::default();
        let mut add = |source, kind, scope, path| report.probe(source, kind, scope, path, settings);
        if let Some(codex) = &homes.codex {
            for name in ["AGENTS.override.md", "AGENTS.md"] {
                add(Codex, Instruction, User, codex.join(name));
            }
            add(Codex, SkillDirectory, User, codex.join("skills"));
            add(Codex, McpConfig, User, codex.join("config.toml"));
        }
        if let Some(claude) = &homes.claude {
            add(Claude, Instruction, User, claude.join("CLAUDE.md"));
            add(Claude, SkillDirectory, User, claude.join("skills"));
        }
        if let Some(home) = &homes.home {
            add(Agents, SkillDirectory, User, home.join(".agents/skills"));
        }
        if let Some(state) = &homes.claude_state {
            add(Claude, McpConfig, User, state.clone());
        }
        for dir in self.project_dirs() {
            for name in CLAUDE_PROJECT_FILES {
                add(Claude, Instruction, Project, dir.join(name));
            }
            add(Codex, Instruction, Project, dir.join("AGENTS.override.md"));
            for (source, name) in [
                (Agents, ".agents/skills"),
                (Codex, ".codex/skills"),
                (Claude, ".claude/skills"),
            ] {
                add(source, SkillDirectory, Project, dir.join(name));
            }
            add(Codex, McpConfig, Project, dir.join(".codex/config.toml"));
            if dir == self.root {
                add(Claude, McpConfig, Project, dir.join(".mcp.json"));
            }
        }
        report
    }
}

pub(crate) const CLAUDE_PROJECT_FILES: [&str; 4] = [
    ".claude/AGENTS.md",
    "CLAUDE.md",
    ".claude/CLAUDE.md",
    "CLAUDE.local.md",
];
