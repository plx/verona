//! Host-provided workspace trust and effective executable settings (#184).

use super::{
    Config, KeyPath, Layer, LayerData, PermissionMode, SettingsError, insert, merge, parse_mode,
};
use verona_config::layer::Source;

pub(super) fn mode(config: &Config) -> Result<PermissionMode, SettingsError> {
    Ok(config
        .get(&KeyPath::new(["permissions", "default_mode"]))
        .map(parse_mode)
        .transpose()?
        .unwrap_or_default())
}

/// Preserve source order for effective policy leaves. Untrusted checkout rules
/// may request an approval or deny it. Only the host can supply allowances.
pub(super) fn policy(config: &Config, host: &Config) -> Result<Vec<toml::Table>, SettingsError> {
    let layers = config.layers();
    let mut values = vec![toml::Table::new(); layers.len()];
    let mode_path = KeyPath::new(["permissions", "default_mode"]);
    let allow = KeyPath::new(["permissions", "allow"]);
    let requested = mode(config)?;
    let clipped = !config.workspace_trusted() && requested.limited_by(mode(host)?) != requested;
    let privileged = |key: &KeyPath| {
        (clipped && key == &mode_path) || (!config.workspace_trusted() && key == &allow)
    };
    let permissions = KeyPath::new(["permissions"]);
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
            && key == &KeyPath::new(["permissions", "rules"]);
        record_leaf(
            layers,
            &mut values,
            key,
            &provenance.effective,
            restrict_rules,
        );
    }
    for (index, layer) in layers.iter().enumerate().rev().filter(|(_, layer)| {
        config.workspace_trusted() || !matches!(layer.layer(), Layer::Project | Layer::Local)
    }) {
        if let Some(command) = crate::checks::command(layer.values())? {
            insert(
                &mut values[index],
                KeyPath::new(["checks", "after_edit"]).segments(),
                command.into(),
            );
            break;
        }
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
    let key = KeyPath::new(["permissions", "default_mode"]);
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
        return Ok((saved, false));
    };
    let mut checkout_check = false;
    for (layer, values) in config
        .layers()
        .iter()
        .zip(policy(config, &config.host_settings()?)?)
    {
        if values.contains_key("checks") {
            checkout_check = matches!(layer.layer(), Layer::Project | Layer::Local);
        }
        merge(&mut saved, &values);
    }
    Ok((saved, checkout_check))
}
