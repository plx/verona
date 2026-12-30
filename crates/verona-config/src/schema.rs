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
//!
//! An owner whose type rejects unknown fields reports a misspelled key when it
//! reads the section. An owner that looks up single keys does not notice one,
//! and a session can start without reading a section at all. Such a section
//! lists its keys in [`SectionSpec::known_keys`], and the loader warns about any
//! other (#1228). [`PERMISSIONS`] lists none, because its owner refuses an
//! unknown key instead.
//!
//! Each section has a [`SectionScope`]. A [`SectionScope::HostOnly`]
//! section, such as [`SANDBOX`], is read only from host settings, and the
//! loader warns when a project or checkout-local file sets it. A
//! [`SectionScope::Trusted`] section, such as [`HOOKS`], takes effect from
//! those two files only in a trusted checkout.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use toml::Table;

use crate::layer::{KeyPath, Layer};

/// A named top-level section and the crate that owns its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SectionSpec {
    /// The section's key, such as `roles`.
    pub name: &'static str,
    /// The crate that defines and validates the section's contents.
    pub owner: &'static str,
    /// Which layers the owner reads the section from.
    pub scope: SectionScope,
    /// One line on what the section configures.
    pub summary: &'static str,
    /// The tables whose keys the loader checks, because a session can start
    /// without a reader that reports an unknown one. Empty when the owner
    /// refuses an unknown key itself each time it reads the section.
    pub known_keys: &'static [KnownKeys],
}

/// Every key that one table of a section takes. The loader warns about any
/// other key there ([`crate::load::WarningKind::UnknownKey`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KnownKeys {
    /// The table's path inside the section, empty for the section itself.
    pub table: &'static [&'static str],
    /// The keys.
    pub keys: &'static [&'static str],
}

/// Which configuration layers a section takes effect from.
///
/// The scope describes how the section's owner reads it; the loader does
/// not filter values by scope. It warns instead when a project or
/// checkout-local file sets a [`SectionScope::HostOnly`] section (see
/// [`crate::load::WarningKind::HostOnlySection`]). The command line asks
/// for checkout trust when either file sets a [`SectionScope::Trusted`]
/// section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SectionScope {
    /// Every layer can set the section, subject to its owner's own rules
    /// for single keys: allow rules and a wider default mode in
    /// `[permissions]` need a trusted checkout,
    /// `instructions.external_imports` comes from host settings only, and a
    /// checkout can only add to the lists in [`crate::ignore_files`].
    Any,
    /// Every layer can set the section, but the owner ignores what the
    /// project file and the checkout-local file set until the host trusts
    /// the checkout ([`crate::load::Config::workspace_trusted`]). Use this
    /// scope for a section that runs commands or starts servers and that a
    /// repository may supply.
    ///
    /// Trust makes those two files count, which it never does for a
    /// [`SectionScope::HostOnly`] section, so the loader does not warn
    /// about them. An owner may still take single keys, such as
    /// `lsp.tools`, from host settings only.
    Trusted,
    /// The owner reads the section only from
    /// [`crate::load::Config::host_settings`], so the project file and the
    /// checkout-local file cannot set it, even in a trusted checkout.
    HostOnly,
}

impl SectionScope {
    /// Whether a value that `layer` sets for a section of this scope can
    /// take effect.
    ///
    /// Trust is decided for a checkout, not for a layer, so
    /// [`SectionScope::Trusted`] admits every layer, as
    /// [`SectionScope::Any`] does. The section's owner checks the trust.
    ///
    /// ```
    /// use verona_config::layer::Layer;
    /// use verona_config::schema::SectionScope;
    ///
    /// assert!(SectionScope::HostOnly.admits(Layer::Personal));
    /// assert!(!SectionScope::HostOnly.admits(Layer::Project));
    /// assert!(SectionScope::Any.admits(Layer::Local));
    /// assert!(SectionScope::Trusted.admits(Layer::Local));
    /// ```
    #[must_use]
    pub fn admits(self, layer: Layer) -> bool {
        match self {
            Self::Any | Self::Trusted => true,
            Self::HostOnly => crate::load::is_host_layer(layer),
        }
    }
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
        scope: SectionScope::Any,
        summary: "Role definitions and per-role preferences.",
        known_keys: &[],
    };

    /// Provider settings and priority (#78).
    pub const PROVIDERS: SectionSpec = SectionSpec {
        name: "providers",
        owner: "verona-roles",
        scope: SectionScope::Any,
        summary: "Provider settings, per-provider role preferences and provider priority.",
        known_keys: &[],
    };

    /// Permission rules and modes.
    pub const PERMISSIONS: SectionSpec = SectionSpec {
        name: "permissions",
        owner: "verona-permissions",
        scope: SectionScope::Any,
        summary: "Permission rules, modes and approvals.",
        known_keys: &[],
    };

    /// The host-approved login environment for shell tools.
    pub const LOGIN_ENVIRONMENT: SectionSpec = SectionSpec {
        name: "login_environment",
        owner: "verona-exec",
        scope: SectionScope::HostOnly,
        summary: "Host-approved login shell and toolchain paths for trusted Unix sessions.",
        known_keys: &[],
    };

    /// Structured user questions and unattended fallback.
    pub const ASK_USER: SectionSpec = SectionSpec {
        name: "ask_user",
        owner: "verona-tools-session",
        scope: SectionScope::HostOnly,
        summary: "Default numbered answer and interactive question timeout.",
        known_keys: &[],
    };

    /// Checks the engine runs after successful file edits.
    pub const CHECKS: SectionSpec = SectionSpec {
        name: "checks",
        owner: "verona-core",
        scope: SectionScope::Trusted,
        summary: "Check commands to run after file edits.",
        known_keys: &[KnownKeys {
            table: &[],
            keys: &["after_edit"],
        }],
    };

    /// Configured lifecycle handlers.
    pub const HOOKS: SectionSpec = SectionSpec {
        name: "hooks",
        owner: "verona-hooks",
        scope: SectionScope::Trusted,
        summary: "Lifecycle handlers and their execution limits.",
        known_keys: &[],
    };

    /// Offline rules for typed decision questions.
    pub const DECISION: SectionSpec = SectionSpec {
        name: "decision",
        owner: "verona-decision",
        scope: SectionScope::Any,
        summary: "Configured rules for answering typed decision questions.",
        known_keys: &[
            KnownKeys {
                table: &[],
                keys: &["points", "shadow", "rules", "local", "subq", "jev"],
            },
            KnownKeys {
                table: &["subq"],
                keys: &["timeout_ms", "max_attempts"],
            },
            KnownKeys {
                table: &["jev"],
                keys: &["timeout_ms"],
            },
        ],
    };

    /// Host-configured language servers.
    pub const LSP: SectionSpec = SectionSpec {
        name: "lsp",
        owner: "verona-lsp",
        scope: SectionScope::Trusted,
        summary: "Language server commands and file detection.",
        known_keys: &[],
    };

    /// Project instruction precedence, whether a session loads more files
    /// later, and host-authorized import paths.
    pub const INSTRUCTIONS: SectionSpec = SectionSpec {
        name: "instructions",
        owner: "verona-instructions",
        scope: SectionScope::Any,
        summary: "Instruction file precedence, nested directories and external imports.",
        known_keys: &[],
    };

    /// Which paths the model may see (#869). [`crate::ignore_files`] reads it
    /// for the owner, because its list has a merge rule of its own.
    pub const VISIBILITY: SectionSpec = SectionSpec {
        name: "visibility",
        owner: "verona-tools-fs",
        scope: SectionScope::Any,
        summary: "Ignore files that keep paths away from the model.",
        known_keys: &[],
    };

    /// What file checkpoints leave out (#869). [`crate::ignore_files`] reads
    /// it for the owner. No session reads it, so the loader checks its keys.
    pub const CHECKPOINTS: SectionSpec = SectionSpec {
        name: "checkpoints",
        owner: "verona-checkpoint",
        scope: SectionScope::Any,
        summary: "Ignore files that keep paths out of file checkpoints.",
        known_keys: &[KnownKeys {
            table: &[],
            keys: &["ignore_files"],
        }],
    };

    /// Model-family preferences for the built-in edit tools.
    pub const EDITING: SectionSpec = SectionSpec {
        name: "editing",
        owner: "verona-tools-patch",
        scope: SectionScope::Any,
        summary: "Per-model selection of patch or exact-replace editing.",
        known_keys: &[],
    };

    /// Cumulative engine limits for sessions, scopes and child sessions.
    pub const BUDGETS: SectionSpec = SectionSpec {
        name: "budgets",
        owner: "verona-core",
        scope: SectionScope::HostOnly,
        summary: "Cumulative token, cost, elapsed time and invocation limits for sessions, scopes and child sessions.",
        known_keys: &[],
    };

    /// Prompt cache lifetimes for provider requests.
    pub const PROMPT_CACHE: SectionSpec = SectionSpec {
        name: "prompt_cache",
        owner: "verona-provider-anthropic",
        scope: SectionScope::Any,
        summary: "Cache lifetime for Anthropic prompt breakpoints.",
        known_keys: &[KnownKeys {
            table: &[],
            keys: &["anthropic_ttl"],
        }],
    };

    /// Host-configured Chat Completions deployments.
    pub const CHAT_COMPLETIONS: SectionSpec = SectionSpec {
        name: "chat_completions",
        owner: "verona-provider-compat",
        scope: SectionScope::HostOnly,
        summary: "Chat Completions deployments, headers and model limits.",
        known_keys: &[],
    };

    /// Provider web search and a self-hosted search endpoint.
    pub const WEB_SEARCH: SectionSpec = SectionSpec {
        name: "web_search",
        owner: "verona-tools-web",
        scope: SectionScope::HostOnly,
        summary: "Host permission for provider search and an optional SearXNG endpoint.",
        known_keys: &[],
    };

    /// MCP servers and the tools they expose.
    pub const MCP: SectionSpec = SectionSpec {
        name: "mcp",
        owner: "verona-mcp",
        scope: SectionScope::Trusted,
        summary: "MCP server transports, enablement and tool filters.",
        known_keys: &[KnownKeys {
            table: &[],
            keys: &["servers"],
        }],
    };

    /// OS confinement for approved local shell calls.
    pub const SANDBOX: SectionSpec = SectionSpec {
        name: "sandbox",
        owner: "verona-sandbox",
        scope: SectionScope::HostOnly,
        summary: "Shell confinement: the worker path, network domain rules and the write retry directory.",
        known_keys: &[],
    };

    /// Where to find each provider's API key.
    pub const CREDENTIALS: SectionSpec = SectionSpec {
        name: "credentials",
        owner: "verona-credentials",
        scope: SectionScope::HostOnly,
        summary: "API key sources for each provider: environment variables, files and helper commands.",
        known_keys: &[],
    };
}

/// The sections with a table that takes any key and value, such as a role's
/// `params`, which can hold a token, and [`HOOKS`], whose commands and URLs can
/// hold one. [`crate::load::Config::section`] leaves every rejected value of
/// these sections out of its errors, because a missing brace can turn the whole
/// section into one string.
///
/// [`MCP`] and [`CHAT_COMPLETIONS`] have such a table too, and their owners
/// keep its values out of errors themselves.
pub(crate) const FREE_FORM: &[SectionSpec] = &[ROLES, PROVIDERS, DECISION, LSP, HOOKS];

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
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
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
    /// The `visibility` section.
    pub visibility: Table,
    /// The `checkpoints` section.
    pub checkpoints: Table,
    /// The `prompt_cache` section.
    pub prompt_cache: Table,
    /// The `web_search` section.
    pub web_search: Table,
    /// The `sandbox` section.
    pub sandbox: Table,
    /// The `credentials` section.
    pub credentials: Table,
}

/// Leaves out the sections, whose values can be secrets.
impl fmt::Debug for TopLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TopLevel").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_fields_match_the_builtin_sections() {
        let rendered = Table::try_from(TopLevel::default()).expect("serializes");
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
    fn host_only_sections_take_effect_from_the_layers_host_settings_keep() {
        let host_only: Vec<&str> = BUILTIN_SECTIONS
            .iter()
            .filter(|spec| spec.scope == SectionScope::HostOnly)
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            host_only,
            [
                "login_environment",
                "ask_user",
                "budgets",
                "chat_completions",
                "web_search",
                "sandbox",
                "credentials",
            ]
        );
        let admitted: Vec<Layer> = Layer::ALL
            .into_iter()
            .filter(|layer| SectionScope::HostOnly.admits(*layer))
            .collect();
        assert_eq!(
            admitted,
            [
                Layer::Default,
                Layer::User,
                Layer::Personal,
                Layer::Env,
                Layer::Flags
            ]
        );
        assert!(
            Layer::ALL
                .into_iter()
                .all(|layer| SectionScope::Any.admits(layer))
        );
    }

    #[test]
    fn the_sections_that_run_code_need_a_trusted_checkout() {
        let trusted: Vec<&str> = BUILTIN_SECTIONS
            .iter()
            .filter(|spec| spec.scope == SectionScope::Trusted)
            .map(|spec| spec.name)
            .collect();
        assert_eq!(trusted, ["checks", "hooks", "lsp", "mcp"]);
        // A layer does not know whether its checkout is trusted.
        assert!(
            Layer::ALL
                .into_iter()
                .all(|layer| SectionScope::Trusted.admits(layer))
        );
    }

    #[test]
    fn registering_a_section_makes_it_known() {
        let extra = SectionSpec {
            name: "extra",
            owner: "external",
            scope: SectionScope::Any,
            summary: "Test extension.",
            known_keys: &[],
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
