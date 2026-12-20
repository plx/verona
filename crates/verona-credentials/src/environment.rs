//! Provider credential variables omitted from child-process environments (#165).

use std::{collections::BTreeSet, process::Command};

use crate::resolve::{CredentialsConfig, DEFAULT_ENV_VARS, EnvSource};
use verona_types::secret::{ExposeSecret, Secret};

/// Credential variable names recognized by the host, including every
/// provider's configured aliases. This type contains names only.
#[derive(Clone, Debug)]
pub struct SecretEnvironment {
    names: BTreeSet<String>,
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
        let defaults = DEFAULT_ENV_VARS
            .iter()
            .flat_map(|(_, names)| names.iter().copied());
        let aliases = config
            .providers
            .values()
            .filter_map(|settings| settings.env.as_ref())
            .flatten()
            .map(String::as_str);
        Self {
            names: defaults
                .chain(aliases)
                .filter(|name| !name.is_empty() && !name.contains(['=', '\0']))
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The variables to remove after applying any command-specific overrides.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }

    /// Remove every known credential variable from a child process.
    pub fn scrub(&self, command: &mut Command) {
        for name in self.names() {
            command.env_remove(name);
        }
    }

    /// Visit configured environment credentials for a host's output redactor.
    /// Empty values do not represent credentials.
    pub fn visit_values(&self, source: &impl EnvSource, mut add: impl FnMut(&str)) {
        for name in self.names() {
            if let Some(value) = source.var(name)
                && !value.trim().is_empty()
            {
                let value = Secret::new(value);
                add(value.expose_secret());
                if value.expose_secret().trim() != value.expose_secret() {
                    add(value.expose_secret().trim());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::ProviderCredentials;
    use std::collections::BTreeMap;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test scrubs a Command that it never spawns"
    )]
    fn defaults_and_aliases_are_removed_even_when_overridden_or_unused() {
        let settings = ProviderCredentials {
            env: Some(vec!["WORK_TOKEN".into(), "WORK_TOKEN".into()]),
            ..ProviderCredentials::default()
        };
        let mut config = CredentialsConfig::default();
        config.providers.insert("custom".into(), settings);
        let policy = SecretEnvironment::from_config(&config);
        let env = BTreeMap::from([
            ("WORK_TOKEN".into(), " fake short token ".into()),
            ("OPENROUTER_API_KEY".into(), "unused fixture".into()),
            ("SUBQUADRATIC_API_TOKEN".into(), "snap fixture".into()),
            ("SUBQ_API_KEY".into(), "snap alias".into()),
            ("NORMAL".into(), "keep".into()),
        ]);
        let mut known = Vec::new();
        policy.visit_values(&env, |v| known.push(v.to_owned()));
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
