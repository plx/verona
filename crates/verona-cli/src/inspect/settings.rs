//! Recorded session settings and configuration provenance at one frontier (#698).

use super::{ProjectDataPaths, reading, session_reader, write_json};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write};
use verona_core::{
    api::{SessionReader, SettingsReadError},
    controls::{ModelOverride, SettingsError},
};
use verona_model::{
    control::{ApprovalModes, ConfigLayer},
    id::{ObjectRef, Seq, SessionId},
    refs::{EventRef, SourceRef},
};
use verona_types::{PermissionMode, RoleId, escape::Escaped};

#[derive(Serialize)]
pub(crate) struct Settings {
    session_id: SessionId,
    pub(crate) as_of_seq: Seq,
    pub(crate) role: RoleId,
    pub(crate) model_overrides: BTreeMap<RoleId, ModelOverride>,
    catalog_ref: Option<ObjectRef>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) approval_modes: ApprovalModes,
    pub(crate) layers: Vec<RecordedLayer>,
}

#[derive(Serialize)]
pub(crate) struct RecordedLayer {
    pub(crate) layer: ConfigLayer,
    pub(crate) applied_by: EventRef,
    pub(crate) values_ref: ObjectRef,
    pub(crate) source: Option<Value>,
}

// Locators can contain paths, commands or URLs. Unrecognized sources can
// contain arbitrary fields. Keep references without expanding either.
fn source_ref(source: &SourceRef) -> Result<Value> {
    Ok(match source {
        SourceRef::External { digest, .. } => json!({"type":"external","digest":digest}),
        SourceRef::Unknown(_) => json!({"type":"unknown"}),
        SourceRef::Event { .. }
        | SourceRef::Entry { .. }
        | SourceRef::Object { .. }
        | SourceRef::Operation { .. }
        | SourceRef::Message { .. }
        | SourceRef::Invocation { .. }
        | SourceRef::Session { .. } => serde_json::to_value(source)?,
    })
}

pub(super) fn show(
    out: &mut impl Write,
    json: bool,
    project: &ProjectDataPaths,
    session_id: SessionId,
    through: Option<Seq>,
) -> Result<()> {
    let reader = session_reader(project, session_id)?;
    let head = reader.head()?;
    let at = through.unwrap_or(head);
    ensure!(
        at != Seq::ZERO && at <= head,
        "session {session_id} has no event at sequence {at}"
    );
    let view = read_at(&reader, at, Some(project))?;
    if json {
        write_json(out, &view)
    } else {
        view.write(out)
    }
}

/// A safe projection of one historical position for the command and the inspector.
pub(crate) fn read(reader: &SessionReader, at: Seq) -> Result<Settings> {
    read_at(reader, at, None)
}

fn read_at(
    reader: &SessionReader,
    at: Seq,
    project: Option<&ProjectDataPaths>,
) -> Result<Settings> {
    let session_id = reader.id();
    // Pin both reads before following any object references. Decoder errors
    // can quote private values from a malformed configuration snapshot.
    #[expect(
        clippy::map_err_ignore,
        reason = "the decoder's error can quote private data of a malformed event"
    )]
    let state = reader
        .state_at(at)
        .map_err(|_| anyhow!("cannot read session {session_id} through event {at}"));
    let state = match project {
        Some(project) => state.with_context(|| reading(project, session_id))?,
        None => state?,
    };
    let settings = reader.settings_at(at).map_err(|error| {
        let unread =
            format!("cannot read recorded settings for session {session_id} through event {at}");
        match error {
            // Says that the object is missing, damaged or unreadable, and
            // quotes nothing of its content.
            SettingsReadError::Settings(SettingsError::Store(error)) => {
                anyhow::Error::new(error).context(unread)
            }
            // The decoder's error can quote private values of a malformed
            // configuration snapshot.
            _ => anyhow!(unread),
        }
    })?;
    let layers = state
        .config
        .applied()
        .map(|applied| {
            let config = &applied.config;
            Ok(RecordedLayer {
                layer: config.layer,
                applied_by: applied.applied_by,
                values_ref: config.values_ref,
                source: config.source.as_ref().map(source_ref).transpose()?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Settings {
        session_id,
        as_of_seq: at,
        role: settings.role().to_owned(),
        model_overrides: settings.overrides().clone(),
        catalog_ref: settings.catalog_ref(),
        permission_mode: settings.permission_mode(),
        approval_modes: state.controls.approval,
        layers,
    })
}

pub(crate) fn name(value: impl Serialize) -> Result<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .context("expected a settings name")?
        .to_owned())
}

impl Settings {
    fn write(&self, out: &mut impl Write) -> Result<()> {
        writeln!(
            out,
            "Session {}  through event {}",
            self.session_id, self.as_of_seq
        )?;
        writeln!(out, "Role  {}", Escaped::line(&self.role))?;
        writeln!(out, "Tool permission mode  {}", name(self.permission_mode)?)?;
        let modes = self.approval_modes;
        writeln!(
            out,
            "Approval modes  tools {}  lifecycle {}  disposition {}  signal {}",
            name(modes.tool_permission)?,
            name(modes.lifecycle_proposal)?,
            name(modes.disposition)?,
            name(modes.signal_resolution)?
        )?;
        if let Some(catalog) = self.catalog_ref {
            writeln!(out, "Catalog  {catalog}")?;
        }
        writeln!(out, "Model overrides ({})", self.model_overrides.len())?;
        for (role, pin) in &self.model_overrides {
            write!(
                out,
                "  {}  {}/{}",
                Escaped::line(role),
                Escaped::line(&pin.provider),
                Escaped::line(&pin.model)
            )?;
            if let Some(effort) = pin.effort {
                write!(out, "  effort {}", name(effort)?)?;
            }
            writeln!(out)?;
        }
        writeln!(out, "Configuration layers ({})", self.layers.len())?;
        for layer in &self.layers {
            write!(
                out,
                "  {}  event {}  values {}",
                name(layer.layer)?,
                layer.applied_by.event_id,
                layer.values_ref
            )?;
            if let Some(source) = &layer.source {
                write!(out, "  source {source}")?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{prelude::any, prop_assert_eq, proptest};

    proptest! {
        #[test]
        fn locators_and_unknown_fields_do_not_contribute_to_the_summary(
            value in any::<String>(),
            with_digest in any::<bool>(),
        ) {
            let digest = with_digest.then(|| ObjectRef::of(b"fixture"));
            let external = SourceRef::External {locator:value.clone(),digest};
            let other:SourceRef = serde_json::from_value(json!({"type":"new_source","opaque":value})).unwrap();
            prop_assert_eq!(source_ref(&external).unwrap(),json!({"type":"external","digest":digest}));
            prop_assert_eq!(source_ref(&other).unwrap(),json!({"type":"unknown"}));
        }
    }
}
