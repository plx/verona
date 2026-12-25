//! The settings that `verona config validate` checks, in one list (#1465).
//!
//! Each entry reads its setting with the function that a session uses.
//! `verona doctor` goes through the same list, so a new entry says there what
//! the report does with an invalid value. A test runs both commands and
//! `verona run` with a valid and an invalid value of each section.

use super::{
    catalog::{self, LoadError},
    hooks, instruction_settings, mcp_servers, permission_home,
    providers::chat::Clients,
    sandbox, shell, skill_grants, validate_permissions, visibility, web_search,
};
use anyhow::Result;
use verona_config::{
    ignore_files,
    layer::KeyPath,
    load::Config,
    paths::StorageLayout,
    schema::{
        ASK_USER, BUDGETS, CHAT_COMPLETIONS, CHECKPOINTS, CHECKS, CREDENTIALS, DECISION, EDITING,
        HOOKS, INSTRUCTIONS, LOGIN_ENVIRONMENT, LSP, MCP, PERMISSIONS, PROMPT_CACHE, PROVIDERS,
        ROLES, SANDBOX, SectionSpec, VISIBILITY, WEB_SEARCH,
    },
};
use verona_core::{checks, controls, decisions};
use verona_credentials::{environment::SecretEnvironment, resolve::CredentialsConfig};
use verona_instructions::config_root;
use verona_tools_patch::selection::EditPolicy;
use verona_types::AbsolutePath;

/// What the readers take.
pub(crate) struct Views<'a> {
    /// The settings of all layers.
    pub(crate) config: &'a Config,
    /// The settings without those of the checkout.
    pub(crate) host: &'a Config,
    pub(crate) layout: &'a StorageLayout,
    pub(crate) cwd: &'a AbsolutePath,
}

/// The failed check of `verona doctor` for a setting that no session can start
/// with.
pub(crate) struct Failure {
    pub(crate) name: &'static str,
    /// Whether the report shows the reader's error. If not, it names only the
    /// key and where it is set, because the error can quote the value.
    pub(crate) shows_error: bool,
    pub(crate) fix: &'static str,
}

impl Failure {
    /// A check that shows the reader's error.
    pub(crate) const fn shown(name: &'static str, fix: &'static str) -> Self {
        Self {
            name,
            shows_error: true,
            fix,
        }
    }

    /// A check that shows only the key and where it is set.
    const fn located(name: &'static str, fix: &'static str) -> Self {
        Self {
            name,
            shows_error: false,
            fix,
        }
    }
}

/// One reader of the settings.
pub(crate) struct Setting {
    /// The sections that this entry checks. A reader can need another one too,
    /// which has an entry of its own. Empty for a file of its own beside the
    /// configuration files.
    pub(crate) sections: &'static [SectionSpec],
    pub(crate) read: fn(&Views<'_>) -> Result<()>,
    /// `None` if doctor has no failed check here. The entry says why.
    pub(crate) doctor: Option<Failure>,
}

impl Setting {
    /// Whether this entry checks the section of `key`.
    pub(crate) fn owns(&self, key: &KeyPath) -> bool {
        self.sections
            .iter()
            .any(|section| key.starts_with(&section.path()))
    }
}

const SEE_REASON: &str = "Run verona config validate for the reason, then correct the setting.";

/// Every reader. `config validate` stops at the first error.
pub(crate) const SETTINGS: &[Setting] = &[
    Setting {
        sections: &[INSTRUCTIONS],
        read: |s| instruction_settings(s.config, s.host).map(drop),
        doctor: Some(Failure::located("layouts", SEE_REASON)),
    },
    Setting {
        sections: &[VISIBILITY],
        read: |s| visibility(s.config).map(drop),
        doctor: Some(Failure::located("layouts", SEE_REASON)),
    },
    Setting {
        sections: &[CREDENTIALS],
        read: |s| Ok(s.host.get_section::<CredentialsConfig>().map(drop)?),
        doctor: Some(Failure::shown(
            "credentials",
            "Check the credentials.<provider> table in host settings.",
        )),
    },
    Setting {
        sections: &[CHAT_COMPLETIONS],
        read: |s| Clients::load(s.host).map(drop),
        doctor: Some(Failure::shown(
            "transport.chat_completions",
            "Check chat_completions in the host settings.",
        )),
    },
    Setting {
        // The user's models.json, on top of the catalog in use.
        sections: &[],
        read: |s| match Clients::load(s.host) {
            Ok(chat) => catalog::load(s.layout, &chat)
                .map(drop)
                .map_err(LoadError::with_file),
            // The entry above returns this error.
            Err(_) => Ok(()),
        },
        doctor: Some(Failure::shown(
            "catalog",
            "Correct models.json in the configuration directory, or move it away.",
        )),
    },
    Setting {
        sections: &[ROLES, PROVIDERS],
        read: |s| Ok(verona_roles::config::load_roles(s.config).map(drop)?),
        doctor: Some(Failure::located(
            "roles",
            "Check role definitions, fallback references and provider preferences. Run verona config validate for the reason.",
        )),
    },
    Setting {
        sections: &[SANDBOX],
        read: |s| sandbox(s.host, s.cwd.as_path()).map(drop),
        doctor: Some(Failure::shown(
            "sandbox",
            "Check the host [sandbox] section and workspace.",
        )),
    },
    Setting {
        sections: &[LOGIN_ENVIRONMENT],
        read: |s| match sandbox(s.host, s.cwd.as_path()) {
            Ok(_) => shell(s.host, s.cwd.as_path()).map(drop),
            // The entry above returns this error.
            Err(_) => Ok(()),
        },
        doctor: Some(Failure::shown(
            "login_environment",
            "Check [login_environment] in the host settings.",
        )),
    },
    Setting {
        sections: &[WEB_SEARCH],
        read: |s| web_search(s.host).map(drop),
        doctor: Some(Failure::shown(
            "web_search",
            "Check [web_search] in the host settings.",
        )),
    },
    Setting {
        sections: &[PERMISSIONS],
        read: |s| {
            validate_permissions(s.config, s.host, s.cwd.as_path(), permission_home()).map(drop)
        },
        doctor: Some(Failure::located("permissions", SEE_REASON)),
    },
    Setting {
        sections: &[PERMISSIONS],
        read: |s| skill_grants(s.config, s.cwd).map(drop),
        doctor: Some(Failure::located(
            "permissions.skill_grants",
            "Give each entry its own absolute manifest path without '..' and an allow list of supported rules. Run verona config validate for the reason.",
        )),
    },
    Setting {
        sections: &[HOOKS],
        read: |s| {
            // The switch for the Claude imports is read first, and an error in
            // it would hide one in this section.
            verona_hooks::config::load(
                s.config,
                s.cwd.as_path(),
                &config_root(s.cwd)?,
                false,
                None,
            )?;
            hooks(s.config, s.host, s.cwd).map(drop)
        },
        // The hook loader's errors show a handler's name and no other value.
        doctor: Some(Failure::shown(
            "hooks",
            "Run verona config validate to check hook configuration.",
        )),
    },
    Setting {
        sections: &[LSP],
        read: |s| Ok(verona_lsp::registry::Registry::from_config(s.config).map(drop)?),
        doctor: Some(Failure::located("lsp", SEE_REASON)),
    },
    Setting {
        sections: &[EDITING],
        read: |s| Ok(s.config.section::<EditPolicy>(&EDITING).map(drop)?),
        doctor: Some(Failure::located("editing", SEE_REASON)),
    },
    Setting {
        sections: &[BUDGETS],
        read: |s| Ok(controls::validate_budgets(s.host)?),
        doctor: Some(Failure::located("budgets", SEE_REASON)),
    },
    Setting {
        sections: &[ASK_USER],
        read: |s| Ok(controls::validate_question_defaults(s.host)?),
        doctor: Some(Failure::located("ask_user", SEE_REASON)),
    },
    Setting {
        sections: &[PROMPT_CACHE],
        read: |s| Ok(controls::anthropic_cache_ttl(s.config).map(drop)?),
        doctor: Some(Failure::located("prompt_cache.anthropic_ttl", SEE_REASON)),
    },
    Setting {
        sections: &[CHECKS],
        read: |s| Ok(checks::configured(s.config.execution_settings()?.as_ref()).map(drop)?),
        doctor: Some(Failure::located("checks.after_edit", SEE_REASON)),
    },
    Setting {
        sections: &[DECISION],
        read: |s| Ok(decisions::shadow::Config::local_rules(s.host).map(drop)?),
        doctor: Some(Failure::located("decision.shadow", SEE_REASON)),
    },
    Setting {
        sections: &[DECISION],
        read: |s| {
            decisions::validate_config(s.config)?;
            verona_decision::rules::RulesBackend::from_config(s.config)?;
            verona_decision::local::LocalBackend::from_config(s.host)?;
            verona_decision::subq::SubqConfig::from_config(s.host)?;
            verona_decision::jev::JevConfig::from_config(s.host)?;
            Ok(())
        },
        // A session starts without these.
        doctor: None,
    },
    Setting {
        sections: &[CHECKPOINTS],
        read: |s| Ok(ignore_files::checkpoints(s.config).map(drop)?),
        // A session starts without them.
        doctor: None,
    },
    Setting {
        sections: &[MCP],
        read: |s| {
            let credentials = s
                .host
                .get_section::<CredentialsConfig>()?
                .unwrap_or_default();
            let secrets = SecretEnvironment::from_config(&credentials);
            mcp_servers(s.config, s.host, s.layout, s.cwd, &secrets).map(drop)
        },
        // The report has a check for each server.
        doctor: None,
    },
];

#[cfg(test)]
mod tests {
    use super::SETTINGS;
    use verona_config::schema::Schema;

    #[test]
    fn the_list_has_every_built_in_section() {
        for section in Schema::builtin().sections() {
            assert!(
                SETTINGS.iter().any(|setting| setting.owns(&section.path())),
                "add an entry for [{}]",
                section.name
            );
        }
    }
}
