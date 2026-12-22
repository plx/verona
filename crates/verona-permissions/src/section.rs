//! The keys of the `[permissions]` section. Owned by #1228 (Unknown keys in
//! sections that accept them silently).
//!
//! Each key has its own reader, which looks it up by name and so does not
//! notice a misspelled one. [`check_keys`] does. Whoever reads the section's
//! rules calls it first: without it a misspelled `deny` or `ask` drops the
//! restriction, and the session runs with fewer rules than its settings hold.

use verona_config::{
    layer::{KeyPath, Source},
    load::{Config, ConfigError},
    schema::{PERMISSIONS, default_permission_mode_key},
};
use verona_types::PermissionMode;

use crate::approval::TIMEOUT_KEY;

/// Every key that a reader of the section takes.
const KEYS: [&str; 7] = [
    "rules",
    "deny",
    "ask",
    "allow",
    "default_mode",
    TIMEOUT_KEY,
    "skill_grants",
];

/// Refuses a key in `[permissions]` that no reader takes, whichever layer
/// sets it. The checkout's own files are no exception: they can add
/// restrictions without the host's trust, and a misspelled one is lost there
/// too.
///
/// # Errors
///
/// [`ConfigError::Invalid`] with the key, its source and the known keys. It
/// leaves out the value, which can be anything.
pub fn check_keys(config: &Config) -> Result<(), ConfigError> {
    let section = config.get(&PERMISSIONS.path()).and_then(|v| v.as_table());
    let unknown = section
        .into_iter()
        .flat_map(|table| table.keys())
        .find(|name| !KEYS.contains(&name.as_str()));
    match unknown {
        Some(name) => Err(invalid(
            config,
            PERMISSIONS.key([name]),
            format!("unknown key, expected one of {}", quoted(KEYS)),
        )),
        None => Ok(()),
    }
}

/// The permission mode in `permissions.default_mode`, or the default mode when
/// no layer sets the key.
///
/// # Errors
///
/// [`ConfigError::Invalid`] with the key, its source and the known modes when
/// the value names none of them. It leaves the value out.
pub fn default_mode(config: &Config) -> Result<PermissionMode, ConfigError> {
    let key = default_permission_mode_key();
    let Some(value) = config.get(&key) else {
        return Ok(PermissionMode::default());
    };
    PermissionMode::ALL
        .into_iter()
        .find(|mode| value.as_str() == Some(mode.as_str()))
        .ok_or_else(|| {
            let modes = quoted(PermissionMode::ALL.map(PermissionMode::as_str));
            invalid(config, key, format!("expected one of {modes}"))
        })
}

/// An error about `key` that shows none of what the configuration sets there.
fn invalid(config: &Config, key: KeyPath, message: String) -> ConfigError {
    ConfigError::Invalid {
        at: config.locate(&key).map(Source::without_override_value),
        key,
        message,
    }
}

fn quoted<const N: usize>(names: [&str; N]) -> String {
    names.map(|name| format!("`{name}`")).join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::Effect;
    use verona_config::{
        layer::{Layer, LayerData},
        load::Loader,
        schema::Schema,
    };

    fn load(settings: &[&str]) -> Config {
        Loader::new()
            .flags(settings.iter().copied())
            .load()
            .unwrap()
    }

    #[test]
    fn every_key_with_a_reader_is_known() {
        check_keys(&load(&[])).unwrap();
        for key in [
            "rules",
            "skill_grants",
            "default_mode",
            TIMEOUT_KEY,
            Effect::Deny.as_str(),
            Effect::Ask.as_str(),
            Effect::Allow.as_str(),
        ] {
            // The key's own reader checks its value.
            check_keys(&load(&[&format!("permissions.{key}=1")])).unwrap();
        }
    }

    #[test]
    fn an_unknown_key_is_refused_without_its_value() {
        let expected = "unknown key, expected one of `rules`, `deny`, `ask`, `allow`, \
                        `default_mode`, `approval_timeout_ms`, `skill_grants`";
        for setting in [
            "permissions.denny=['private-sentinel']",
            "permissions.denny.inner='private-sentinel'",
            "permissions={deny=[], denny='private-sentinel'}",
        ] {
            assert_eq!(
                check_keys(&load(&[setting])).unwrap_err().to_string(),
                format!(
                    "command-line overrides (flags layer): key `permissions.denny`: {expected}"
                )
            );
        }

        // The message shows an escape character in a checkout's key as text.
        let checkout = LayerData::from_toml(
            Layer::Project,
            "project.toml",
            "[permissions]\ndeny = []\n\"\\u001b[2J\" = 1\n",
        )
        .unwrap();
        let config = Config::from_layers(Schema::builtin(), vec![checkout]).unwrap();
        assert_eq!(
            check_keys(&config).unwrap_err().to_string(),
            format!(
                r#"project.toml:3:1 (project layer): key `permissions."\u001B[2J"`: {expected}"#
            )
        );
    }

    #[test]
    fn a_wrong_default_mode_names_its_source_and_the_known_modes_without_the_value() {
        assert_eq!(default_mode(&load(&[])).unwrap(), PermissionMode::default());
        for mode in PermissionMode::ALL {
            let setting = format!("permissions.default_mode={mode}");
            assert_eq!(default_mode(&load(&[&setting])).unwrap(), mode);
        }
        for value in ["private-sentinel", "['private-sentinel']", "5"] {
            let setting = format!("permissions.default_mode={value}");
            assert_eq!(
                default_mode(&load(&[&setting])).unwrap_err().to_string(),
                "command-line overrides (flags layer): key `permissions.default_mode`: expected \
                 one of `plan`, `default`, `accept-edits`, `bypass`"
            );
        }
    }
}
