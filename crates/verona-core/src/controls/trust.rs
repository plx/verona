//! Host-provided workspace trust and effective executable settings (#184).

use super::{
    Config, KeyPath, Layer, LayerData, PermissionMode, SettingsError, insert, merge, parse_mode,
};
use verona_config::layer::Source;
use verona_config::schema::{CHECKS, PERMISSIONS, default_permission_mode_key};
use verona_permissions::section::default_mode;

/// Preserve source order for effective policy leaves. Untrusted checkout rules
/// may request an approval or deny it. Only the host can supply allowances.
pub(super) fn policy(config: &Config, host: &Config) -> Result<Vec<toml::Table>, SettingsError> {
    let layers = config.layers();
    let mut values = vec![toml::Table::new(); layers.len()];
    let mode_path = default_permission_mode_key();
    let allow = PERMISSIONS.key(["allow"]);
    let requested = default_mode(config)?;
    let clipped =
        !config.workspace_trusted() && requested.limited_by(default_mode(host)?) != requested;
    let privileged = |key: &KeyPath| {
        (clipped && key == &mode_path) || (!config.workspace_trusted() && key == &allow)
    };
    let permissions = PERMISSIONS.path();
    for (key, provenance) in config
        .provenance_under(&permissions)
        .filter(|(key, _)| !privileged(key))
        .chain(
            host.provenance_under(&permissions)
                .filter(|(key, _)| privileged(key)),
        )
    {
        let restrict_rules = !config.workspace_trusted()
            && matches!(provenance.effective.layer, Layer::Project | Layer::Local)
            && key == &PERMISSIONS.key(["rules"]);
        record_leaf(
            layers,
            &mut values,
            key,
            &provenance.effective,
            restrict_rules,
        );
    }
    // The highest layer that may start a process supplies the check.
    let check = CHECKS.key(["after_edit"]);
    let supplier = layers.iter().rposition(|layer| {
        (config.workspace_trusted() || !matches!(layer.layer(), Layer::Project | Layer::Local))
            && check.lookup(layer.values()).is_some()
    });
    if let Some(index) = supplier
        && let Some(command) = crate::checks::configured(config.execution_settings()?.as_ref())?
    {
        insert(&mut values[index], check.segments(), command.into());
    }
    Ok(values)
}

/// Record a leaf only on the layer which supplied it in the loader's merge.
pub(super) fn record_leaf(
    layers: &[LayerData],
    output: &mut [toml::Table],
    key: &KeyPath,
    source: &Source,
    restrict_rules: bool,
) {
    let Some((index, value)) = layers.iter().enumerate().rev().find_map(|(index, layer)| {
        let value = key.lookup(layer.values())?;
        (layer.source_of(key) == *source).then_some((index, value))
    }) else {
        return;
    };
    let mut value = value.clone();
    if restrict_rules && let Some(rules) = value.as_array_mut() {
        rules.retain(|rule| rule.get("effect").and_then(toml::Value::as_str) != Some("allow"));
    }
    insert(&mut output[index], key.segments(), value);
}

pub(super) fn limit_recorded_mode(
    values: &mut toml::Table,
    ceiling: PermissionMode,
) -> Result<(), SettingsError> {
    let key = default_permission_mode_key();
    let requested = key
        .lookup(values)
        .map(parse_mode)
        .transpose()?
        .unwrap_or_default();
    let limited = requested.limited_by(ceiling);
    if requested != limited {
        insert(values, key.segments(), toml::Value::try_from(limited)?);
    }
    Ok(())
}

/// Re-evaluate only policy settings on a trust transition. Role history, budgets
/// and unrelated recorded configuration keep their session-scoped values.
pub(super) fn refresh(
    mut saved: toml::Table,
    config: Option<&Config>,
) -> Result<(toml::Table, bool), SettingsError> {
    let previous_mode = default_permission_mode_key()
        .lookup(&saved)
        .map(parse_mode)
        .transpose()?
        .unwrap_or_default();
    saved.remove(CHECKS.name);
    saved.remove(PERMISSIONS.name);
    let Some(config) = config else {
        let restricted = previous_mode.limited_by(PermissionMode::default());
        insert(
            &mut saved,
            default_permission_mode_key().segments(),
            toml::Value::try_from(restricted)?,
        );
        return Ok((saved, false));
    };
    let mut checkout_check = false;
    for (layer, values) in config
        .layers()
        .iter()
        .zip(policy(config, &config.host_settings()?)?)
    {
        if values.contains_key(CHECKS.name) {
            checkout_check = matches!(layer.layer(), Layer::Project | Layer::Local);
        }
        merge(&mut saved, &values);
    }
    Ok((saved, checkout_check))
}
