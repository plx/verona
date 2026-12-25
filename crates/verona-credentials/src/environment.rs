//! Host-only variables omitted from child-process environments (#165, #1064).

use std::{collections::BTreeSet, ffi::OsStr, process::Command};

use crate::resolve::{CredentialsConfig, DEFAULT_ENV_VARS, EnvSource, ProviderCredentials};
use verona_types::EnvVarName;
use verona_types::secret::{ExposeSecret, Secret};

/// Credential variable names recognized by the host, including every
/// provider's configured aliases. This type contains names only.
#[derive(Clone, Debug)]
pub struct SecretEnvironment {
    names: BTreeSet<EnvVarName>,
}

impl Default for SecretEnvironment {
    fn default() -> Self {
        Self::from_config(&CredentialsConfig::default())
    }
}

impl SecretEnvironment {
    /// Include the built-in names even when a provider has a configured
    /// replacement. An unused provider credential still belongs to the host.
    #[must_use]
    pub fn from_config(config: &CredentialsConfig) -> Self {
        let defaults = DEFAULT_ENV_VARS.iter().flat_map(|(_, names)| *names);
        let aliases = config
            .providers
            .values()
            .filter_map(ProviderCredentials::env_aliases)
            .flatten();
        Self {
            names: defaults.chain(aliases).cloned().collect(),
        }
    }

    /// Credential variables to remove after command-specific overrides.
    pub fn names(&self) -> impl Iterator<Item = &EnvVarName> {
        self.names.iter()
    }

    /// Is `name` a credential variable? Any text can be asked about, such as
    /// the name of a variable that a command sets.
    #[must_use]
    pub fn contains(&self, name: impl AsRef<OsStr>) -> bool {
        // Each credential name is Unicode, so a name that is not is no match.
        let name = name.as_ref().to_str();
        name.is_some_and(|name| self.names.contains(name))
    }

    /// Remove host credentials and the private logging request after
    /// applying child overrides. Only credentials go to the redactor.
    pub fn scrub(&self, command: &mut Command) {
        command.env_remove(verona_types::LOG_PRIVATE_ENV_VAR);
        // Command accepts override names containing '='. At process launch
        // only the prefix is the name. Remove those explicit entries too.
        let overrides: Vec<_> = command
            .get_envs()
            .filter(|(name, value)| value.is_some() && verona_types::is_log_private_env_var(name))
            .map(|(name, _)| name.to_owned())
            .collect();
        for name in overrides {
            command.env_remove(name);
        }
        for name in self.names() {
            command.env_remove(name);
        }
    }

    /// Visit configured environment credentials for a host's output redactor.
    /// Skip blanks. Include both original and trimmed spellings when they differ.
    pub fn visit_values(&self, source: &impl EnvSource, mut add: impl FnMut(&Secret)) {
        for name in self.names() {
            if let Some(value) = source.var(name).map(Secret::new)
                && !value.is_blank()
            {
                add(&value);
                let raw = value.expose_secret();
                if raw.trim() != raw {
                    add(&Secret::new(raw.trim()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test checks explicit child environment entries without spawning"
    )]
    fn disclosure_overrides_are_removed_before_the_child_sees_assignments() {
        let policy = SecretEnvironment::default();
        let reserved = verona_types::LOG_PRIVATE_ENV_VAR;
        let other = format!("{reserved}_OTHER");
        let alias = format!("{reserved}=synthetic");
        let mixed = alias.to_ascii_lowercase();
        for inherit in [true, false] {
            let mut command = Command::new("fixture");
            if !inherit {
                command.env_clear();
            }
            command
                .env(reserved, "1")
                .env(&alias, "1")
                .env(&mixed, "1")
                .env(&other, "ok");
            policy.scrub(&mut command);
            let remains = |name: &str| {
                command
                    .get_envs()
                    .any(|(key, value)| key == name && value.is_some())
            };
            assert!(!remains(reserved));
            assert!(!remains(&alias));
            assert_eq!(remains(&mixed), !cfg!(windows));
            assert!(remains(&other));
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test scrubs a Command that it never spawns"
    )]
    fn defaults_and_aliases_are_removed_even_when_overridden_or_unused() {
        let settings = ProviderCredentials {
            env: Some(vec![
                EnvVarName::from_static("WORK_TOKEN"),
                EnvVarName::from_static("WORK_TOKEN"),
                EnvVarName::from_static(verona_types::LOG_PRIVATE_ENV_VAR),
            ]),
            ..ProviderCredentials::default()
        };
        let mut config = CredentialsConfig::default();
        config.providers.insert("custom".into(), settings);
        let policy = SecretEnvironment::from_config(&config);
        for (name, secret) in [
            ("WORK_TOKEN", true),
            ("ANTHROPIC_API_KEY", true),
            (verona_types::LOG_PRIVATE_ENV_VAR, false),
            ("WORK_TOKEN=x", false),
            ("work_token", false),
            ("", false),
        ] {
            assert_eq!(policy.contains(name), secret, "{name:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(!policy.contains(OsStr::from_bytes(b"WORK_TOKEN\xff")));
        }
        let env = BTreeMap::from([
            ("WORK_TOKEN".into(), " fake short token ".into()),
            ("ANTHROPIC_API_KEY".into(), "   ".into()),
            ("OPENROUTER_API_KEY".into(), "unused fixture".into()),
            ("SUBQUADRATIC_API_TOKEN".into(), "snap fixture".into()),
            ("SUBQ_API_KEY".into(), "snap alias".into()),
            (verona_types::LOG_PRIVATE_ENV_VAR.into(), "1".into()),
            ("NORMAL".into(), "keep".into()),
        ]);
        let mut known = Vec::new();
        policy.visit_values(&env, |v| known.push(v.expose_secret().to_owned()));
        assert_eq!(
            known,
            [
                "unused fixture",
                "snap fixture",
                "snap alias",
                " fake short token ",
                "fake short token"
            ]
        );
        let mut cmd = Command::new("fixture");
        cmd.envs(&env);
        policy.scrub(&mut cmd);
        for (key, value) in cmd.get_envs() {
            assert_eq!(value.is_some(), key == "NORMAL");
        }
    }
}
