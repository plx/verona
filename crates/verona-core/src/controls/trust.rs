//! Host-provided workspace trust and effective executable settings (#184).

use super::{Config, KeyPath, PermissionMode, SettingsError, parse_mode};

pub(super) fn mode(config: &Config) -> Result<PermissionMode, SettingsError> {
    Ok(config
        .get(&KeyPath::new(["permissions", "default_mode"]))
        .map(parse_mode)
        .transpose()?
        .unwrap_or_default())
}

/// Re-evaluate only policy settings on a trust transition. Role history, budgets
/// and unrelated recorded configuration keep their session-scoped values.
pub(super) fn refresh(
    mut saved: toml::Table,
    config: Option<&Config>,
) -> Result<toml::Table, SettingsError> {
    let previous_mode = KeyPath::new(["permissions", "default_mode"])
        .lookup(&saved)
        .map(parse_mode)
        .transpose()?
        .unwrap_or_default();
    saved.remove("checks");
    saved.remove("permissions");
    let Some(config) = config else {
        let restricted = previous_mode.limited_by(PermissionMode::default());
        super::insert(
            &mut saved,
            KeyPath::new(["permissions", "default_mode"]).segments(),
            toml::Value::try_from(restricted)?,
        );
        return Ok(saved);
    };
    let host = config.host_settings()?;
    let trusted = config.workspace_trusted();
    let allowed = if trusted { config } else { &host };
    let mode = mode(config)?.limited_by(mode(allowed)?);
    super::insert(
        &mut saved,
        KeyPath::new(["permissions", "default_mode"]).segments(),
        toml::Value::try_from(mode)?,
    );
    if let Some(command) = crate::checks::command(allowed.values())? {
        super::insert(
            &mut saved,
            KeyPath::new(["checks", "after_edit"]).segments(),
            toml::Value::String(command.to_owned()),
        );
    }
    Ok(saved)
}
