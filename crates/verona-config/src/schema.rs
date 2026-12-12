//! The typed top-level configuration schema. Owned by #68 (Layered
//! configuration loader).
//!
//! The top level of a Verona configuration is a set of named sections, each
//! a table owned by one crate. This crate knows the section names, so it can
//! warn about unknown top-level keys and reject a section that is not a
//! table. The contents of a section belong to its owner, which reads it with
//! [`crate::load::Config::section`] or [`crate::load::Config::get`] and its
//! own `serde` type.
//!
//! The built-in sections are those in [`BUILTIN_SECTIONS`]. A crate that adds
//! a section registers it with [`Schema::register`] before loading.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::Table;

/// A named top-level section and the crate that owns its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SectionSpec {
    /// The section's key, such as `roles`.
    pub name: &'static str,
    /// The crate that defines and validates the section's contents.
    pub owner: &'static str,
    /// One line on what the section configures.
    pub summary: &'static str,
}

/// Role definitions and preferences (#78).
pub const ROLES: SectionSpec = SectionSpec {
    name: "roles",
    owner: "verona-roles",
    summary: "Role definitions and per-role preferences.",
};

/// Provider settings and priority (#78).
pub const PROVIDERS: SectionSpec = SectionSpec {
    name: "providers",
    owner: "verona-roles",
    summary: "Provider settings, per-provider role preferences and provider priority.",
};

/// Permission rules and modes.
pub const PERMISSIONS: SectionSpec = SectionSpec {
    name: "permissions",
    owner: "verona-permissions",
    summary: "Permission rules, modes and approvals.",
};

/// Structured user questions and unattended fallback.
pub const ASK_USER: SectionSpec = SectionSpec {
    name: "ask_user",
    owner: "verona-tools-session",
    summary: "Default numbered answer and interactive question timeout.",
};

/// Checks the engine runs after successful file edits.
pub const CHECKS: SectionSpec = SectionSpec {
    name: "checks",
    owner: "verona-core",
    summary: "Check commands to run after file edits.",
};

/// Configured lifecycle handlers.
pub const HOOKS: SectionSpec = SectionSpec {
    name: "hooks",
    owner: "verona-hooks",
    summary: "Lifecycle handlers and their execution limits.",
};

/// Offline rules for typed decision questions.
pub const DECISION: SectionSpec = SectionSpec {
    name: "decision",
    owner: "verona-decision",
    summary: "Configured rules for answering typed decision questions.",
};

/// Host-configured language servers.
pub const LSP: SectionSpec = SectionSpec {
    name: "lsp",
    owner: "verona-lsp",
    summary: "Language server commands and file detection.",
};

/// Project instruction precedence and host-authorized import paths.
pub const INSTRUCTIONS: SectionSpec = SectionSpec {
    name: "instructions",
    owner: "verona-instructions",
    summary: "Instruction file precedence and external imports.",
};

/// Cumulative engine limits for sessions, scopes and child sessions.
pub const BUDGETS: SectionSpec = SectionSpec {
    name: "budgets",
    owner: "verona-core",
    summary: "Cumulative token, cost, elapsed time and invocation limits for sessions, scopes and child sessions.",
};

/// Model-family preferences for the built-in edit tools.
pub const EDITING: SectionSpec = SectionSpec {
    name: "editing",
    owner: "verona-tools-patch",
    summary: "Per-model selection of patch or exact-replace editing.",
};

/// Prompt cache lifetimes for provider requests.
pub const PROMPT_CACHE: SectionSpec = SectionSpec {
    name: "prompt_cache",
    owner: "verona-provider-anthropic",
    summary: "Cache lifetime for Anthropic prompt breakpoints.",
};

/// The sections every [`Schema::builtin`] knows.
pub const BUILTIN_SECTIONS: &[SectionSpec] = &[
    ROLES,
    PROVIDERS,
    PERMISSIONS,
    SectionSpec {
        name: "login_environment",
        owner: "verona-exec",
        summary: "Host-approved login shell and toolchain paths for trusted Unix sessions.",
    },
    ASK_USER,
    CHECKS,
    HOOKS,
    DECISION,
    LSP,
    INSTRUCTIONS,
    EDITING,
    BUDGETS,
    PROMPT_CACHE,
    SectionSpec {
        name: "chat_completions",
        owner: "verona-provider-compat",
        summary: "Host-only Chat Completions deployments, headers and model limits.",
    },
    SectionSpec {
        name: "web_search",
        owner: "verona-tools-web",
        summary: "Host permission for provider search and an optional SearXNG endpoint.",
    },
    SectionSpec {
        name: "mcp",
        owner: "verona-mcp",
        summary: "MCP server transports, enablement and tool filters.",
    },
];

/// The set of known top-level sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    sections: Vec<SectionSpec>,
}

impl Default for Schema {
    fn default() -> Self {
        Self::builtin()
    }
}

impl Schema {
    /// A schema that knows no sections, so every top-level key warns.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            sections: Vec::new(),
        }
    }

    /// A schema with the [`BUILTIN_SECTIONS`].
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            sections: BUILTIN_SECTIONS.to_vec(),
        }
    }

    /// Adds a section, replacing any section of the same name.
    pub fn register(&mut self, spec: SectionSpec) {
        self.sections.retain(|known| known.name != spec.name);
        self.sections.push(spec);
    }

    /// This schema with one more section.
    #[must_use]
    pub fn with_section(mut self, spec: SectionSpec) -> Self {
        self.register(spec);
        self
    }

    /// The section named `name`, if the schema knows it.
    #[must_use]
    pub fn section(&self, name: &str) -> Option<&SectionSpec> {
        self.sections.iter().find(|spec| spec.name == name)
    }

    /// Whether `name` is a known top-level key.
    #[must_use]
    pub fn is_known(&self, name: &str) -> bool {
        self.section(name).is_some()
    }

    /// Every known section, in registration order.
    #[must_use]
    pub fn sections(&self) -> &[SectionSpec] {
        &self.sections
    }
}

/// A section type that knows its own name, for
/// [`crate::load::Config::get`].
///
/// ```
/// use serde::Deserialize;
/// use verona_config::schema::Section;
///
/// #[derive(Deserialize)]
/// struct Permissions {
///     default_mode: String,
/// }
///
/// impl Section for Permissions {
///     const NAME: &'static str = "permissions";
/// }
/// ```
pub trait Section: DeserializeOwned {
    /// The section's top-level key.
    const NAME: &'static str;
}

/// The top level of a configuration, with each built-in section as an
/// untyped table. Missing sections are empty. Keys outside the schema are not
/// kept here; read them from [`crate::load::Config::values`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TopLevel {
    /// The `mcp` section.
    pub mcp: Table,
    /// The `editing` section.
    pub editing: Table,
    /// The `roles` section.
    pub roles: Table,
    /// The `providers` section.
    pub providers: Table,
    /// The `chat_completions` section.
    pub chat_completions: Table,
    /// The `permissions` section.
    pub permissions: Table,
    /// The `login_environment` section.
    pub login_environment: Table,
    /// The `ask_user` section.
    pub ask_user: Table,
    /// The `budgets` section.
    pub budgets: Table,
    /// The `checks` section.
    pub checks: Table,
    /// The `hooks` section.
    pub hooks: Table,
    /// The `decision` section.
    pub decision: Table,
    /// The `lsp` section.
    pub lsp: Table,
    /// The `instructions` section.
    pub instructions: Table,
    /// The `prompt_cache` section.
    pub prompt_cache: Table,
    /// The `web_search` section.
    pub web_search: Table,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_fields_match_the_builtin_sections() {
        let rendered = toml::Table::try_from(TopLevel::default()).expect("serializes");
        let mut fields: Vec<&str> = rendered.keys().map(String::as_str).collect();
        let mut sections: Vec<&str> = BUILTIN_SECTIONS.iter().map(|s| s.name).collect();
        fields.sort_unstable();
        sections.sort_unstable();
        assert_eq!(fields, sections);
    }

    #[test]
    fn registering_a_section_makes_it_known() {
        let extra = SectionSpec {
            name: "extra",
            owner: "external",
            summary: "Test extension.",
        };
        let schema = Schema::builtin().with_section(extra);
        assert!(schema.is_known("extra"));
        assert!(schema.is_known("roles"));
        assert!(!Schema::empty().is_known("roles"));
        assert_eq!(
            schema.clone().with_section(extra).sections().len(),
            schema.sections().len()
        );
    }
}
