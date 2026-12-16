//! The typed top-level configuration schema. Owned by #68 (Layered
//! configuration loader).
//!
//! The top level of a Verona configuration is a set of named sections, each
//! a table owned by one crate. This crate knows the section names, so it can
//! warn about unknown top-level keys and reject a section that is not a
//! table. The contents of a section belong to its owner, which reads it with
//! its own `serde` type through [`crate::load::Config::section`], naming the
//! section's [`SectionSpec`], or through [`crate::load::Config::get_section`]
//! when the type implements [`Section`]. [`SectionSpec::key`] names a key
//! inside a section for [`crate::load::Config::get`].
//!
//! The built-in sections are those in [`BUILTIN_SECTIONS`], each with a
//! constant such as [`ROLES`]. A crate that adds a section registers it with
//! [`Schema::register`] before loading.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::Table;

use crate::layer::KeyPath;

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

impl SectionSpec {
    /// The path of the section itself, such as `permissions`.
    #[must_use]
    pub fn path(&self) -> KeyPath {
        KeyPath::new([self.name])
    }

    /// The path of a key inside the section: `segments` follow the
    /// section's name.
    ///
    /// ```
    /// use verona_config::schema::PERMISSIONS;
    ///
    /// let key = PERMISSIONS.key(["default_mode"]);
    /// assert_eq!(key.to_string(), "permissions.default_mode");
    /// ```
    #[must_use]
    pub fn key<I, S>(&self, segments: I) -> KeyPath
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        KeyPath::new(
            std::iter::once(self.name.to_owned()).chain(segments.into_iter().map(Into::into)),
        )
    }
}

/// Declares the built-in section constants and builds [`BUILTIN_SECTIONS`]
/// from the same list, so that a built-in constant cannot exist without
/// being registered.
macro_rules! builtin_sections {
    ($($(#[$doc:meta])* pub const $constant:ident: SectionSpec = $spec:expr;)*) => {
        $($(#[$doc])* pub const $constant: SectionSpec = $spec;)*

        /// The sections every [`Schema::builtin`] knows, in registration
        /// order.
        pub const BUILTIN_SECTIONS: &[SectionSpec] = &[$($constant),*];

        /// Each built-in constant with the name it is declared under.
        #[cfg(test)]
        const NAMED_SECTIONS: &[(&str, SectionSpec)] = &[$((stringify!($constant), $constant)),*];
    };
}

builtin_sections! {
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

    /// The host-approved login environment for shell tools.
    pub const LOGIN_ENVIRONMENT: SectionSpec = SectionSpec {
        name: "login_environment",
        owner: "verona-exec",
        summary: "Host-approved login shell and toolchain paths for trusted Unix sessions.",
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

    /// Model-family preferences for the built-in edit tools.
    pub const EDITING: SectionSpec = SectionSpec {
        name: "editing",
        owner: "verona-tools-patch",
        summary: "Per-model selection of patch or exact-replace editing.",
    };

    /// Cumulative engine limits for sessions, scopes and child sessions.
    pub const BUDGETS: SectionSpec = SectionSpec {
        name: "budgets",
        owner: "verona-core",
        summary: "Cumulative token, cost, elapsed time and invocation limits for sessions, scopes and child sessions.",
    };

    /// Prompt cache lifetimes for provider requests.
    pub const PROMPT_CACHE: SectionSpec = SectionSpec {
        name: "prompt_cache",
        owner: "verona-provider-anthropic",
        summary: "Cache lifetime for Anthropic prompt breakpoints.",
    };

    /// Host-configured Chat Completions deployments.
    pub const CHAT_COMPLETIONS: SectionSpec = SectionSpec {
        name: "chat_completions",
        owner: "verona-provider-compat",
        summary: "Host-only Chat Completions deployments, headers and model limits.",
    };

    /// Provider web search and a self-hosted search endpoint.
    pub const WEB_SEARCH: SectionSpec = SectionSpec {
        name: "web_search",
        owner: "verona-tools-web",
        summary: "Host permission for provider search and an optional SearXNG endpoint.",
    };

    /// MCP servers and the tools they expose.
    pub const MCP: SectionSpec = SectionSpec {
        name: "mcp",
        owner: "verona-mcp",
        summary: "MCP server transports, enablement and tool filters.",
    };

    /// OS confinement for approved local shell calls.
    pub const SANDBOX: SectionSpec = SectionSpec {
        name: "sandbox",
        owner: "verona-sandbox",
        summary: "Host-only shell confinement: the worker path, network domain rules and the write retry directory.",
    };

    /// Where to find each provider's API key.
    pub const CREDENTIALS: SectionSpec = SectionSpec {
        name: "credentials",
        owner: "verona-credentials",
        summary: "Host-only API key sources for each provider: environment variables, files and helper commands.",
    };
}

/// `permissions.default_mode`, the permission mode a session starts in.
/// The engine and the command line both read it.
#[must_use]
pub fn default_permission_mode_key() -> KeyPath {
    PERMISSIONS.key(["default_mode"])
}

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

/// A section type that knows its own section, for
/// [`crate::load::Config::get_section`].
///
/// ```
/// use serde::Deserialize;
/// use verona_config::schema::{PERMISSIONS, Section, SectionSpec};
///
/// #[derive(Deserialize)]
/// struct Permissions {
///     default_mode: String,
/// }
///
/// impl Section for Permissions {
///     const SPEC: &'static SectionSpec = &PERMISSIONS;
/// }
/// ```
pub trait Section: DeserializeOwned {
    /// The section this type reads.
    const SPEC: &'static SectionSpec;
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
    /// The `sandbox` section.
    pub sandbox: Table,
    /// The `credentials` section.
    pub credentials: Table,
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
    fn the_builtin_schema_knows_every_section_constant() {
        let schema = Schema::builtin();
        let mut names = Vec::new();
        for (constant, spec) in NAMED_SECTIONS {
            assert_eq!(schema.section(spec.name), Some(spec), "{constant}");
            assert_eq!(*constant, spec.name.to_ascii_uppercase(), "{constant}");
            names.push(spec.name);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), BUILTIN_SECTIONS.len(), "section names repeat");

        // Every section constant in this file is declared inside
        // `builtin_sections!`, so none can be left unregistered.
        let declared: Vec<&str> = include_str!("schema.rs")
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("pub const ")?
                    .strip_suffix(": SectionSpec = SectionSpec {")
            })
            .collect();
        let registered: Vec<&str> = NAMED_SECTIONS.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            declared, registered,
            "declare section constants inside builtin_sections!"
        );
    }

    #[test]
    fn keys_start_with_the_section_name() {
        assert_eq!(SANDBOX.path().to_string(), "sandbox");
        assert_eq!(
            CREDENTIALS.key(["my provider", "env"]).to_string(),
            "credentials.\"my provider\".env"
        );
        assert_eq!(
            default_permission_mode_key().segments(),
            ["permissions", "default_mode"]
        );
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
