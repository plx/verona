//! Bind static references to recorded inputs, without activating tools or grants (#1585).

use super::{CapabilityRecordError, RequestPreamble, read_manual};
use crate::{
    controls::{SettingsError, read_stored_object},
    prepare::packages::{DependencyError, FrozenPackages},
};
use serde::Serialize;
use verona_config::resources::BindingError;
use verona_model::capability::Manual;
use verona_model::id::ObjectRef;
use verona_skills::{
    skill::SkillName,
    snapshot::{Available, ManualError, ManualFragment, Snapshot, StaticManual},
};
use verona_store::objects::ObjectStore;
use verona_types::{
    Blake3Digest, MediaType,
    resource::{ResourceKind, ResourceLabel, ResourceName, ResourceRef},
};

/// Invalid or unavailable reference material.
#[derive(Debug, thiserror::Error)]
pub enum ManualBindingError {
    /// References would expand shared assets beyond the inventory cap.
    #[error("manual registration exceeds the package byte limit")]
    Limit,
    /// A skill invocation name failed normalization.
    #[error(transparent)]
    SkillName(#[from] verona_skills::skill::SkillNameError),
    /// The requested guidance is outside the current selection.
    #[error("manual is unavailable in this session")]
    Unavailable,
    /// The immutable package selection cannot be restored.
    #[error(transparent)]
    Packages(#[from] crate::prepare::packages::FreezeError),
    /// An invalid selection or journal conflict prevented a load.
    #[error(transparent)]
    Session(#[from] crate::session::SessionError),
    /// The caller cannot use this public name.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// The declaration has no such dependency.
    #[error(transparent)]
    Dependency(#[from] DependencyError),
    /// A native manual failed validation.
    #[error(transparent)]
    Manual(#[from] ManualError),
    /// Invalid or missing skill catalog.
    #[error(transparent)]
    Catalog(#[from] SettingsError),
    /// The original manual cannot be read or recorded.
    #[error(transparent)]
    Record(#[from] CapabilityRecordError),
    /// Captured content disagrees with its index.
    #[error("manual does not match the frozen inventory")]
    Inconsistent,
}

impl FrozenPackages {
    /// Register one public manual. Resolve any alias with this same package
    /// inventory before calling. No current filesystem inputs are consulted.
    ///
    /// # Errors
    ///
    /// Rejects private, missing, wrongly typed or malformed manuals.
    pub fn manual(&self, label: &ResourceLabel) -> Result<StaticManual, ManualBindingError> {
        let resolved = self.prepared().bindings().resolve(
            None,
            ResourceRef::Absolute(label.clone()),
            ResourceKind::Manual,
        )?;
        self.bind_manual(resolved)
    }

    /// Register a manual referenced by a captured command or tool. The host
    /// supplies the owner from its binding, never from a model argument.
    ///
    /// # Errors
    ///
    /// Refuses missing or malformed resources and undeclared external references.
    pub fn manual_dependency(
        &self,
        owner: &ResourceLabel,
        label: &ResourceLabel,
    ) -> Result<StaticManual, ManualBindingError> {
        let resolved = self.prepared().resolve_dependency(
            owner,
            ResourceRef::Absolute(label.clone()),
            ResourceKind::Manual,
        )?;
        self.bind_manual(resolved)
    }

    fn bind_manual(&self, label: ResourceLabel) -> Result<StaticManual, ManualBindingError> {
        let package = self
            .prepared()
            .inventory()
            .packages()
            .get(&label.package)
            .ok_or(ManualBindingError::Inconsistent)?;
        let revision = self
            .revision(&label.package)
            .ok_or(ManualBindingError::Inconsistent)?;
        Ok(StaticManual::parse(package, label, revision)?)
    }
}

/// Store a complete selection as ordinary capability documents, in author
/// order. Each object includes its host-owned identity. Changing a binding
/// or revision creates different objects even when its text is identical.
/// Storing content has no effect on any session or its permissions.
///
/// # Errors
///
/// An invalid section, encoding error or failed write returns no selection.
pub fn store_fragments(
    store: &dyn ObjectStore,
    manual: &StaticManual,
    section: Option<&ResourceName>,
) -> Result<Vec<ObjectRef>, ManualBindingError> {
    #[derive(Serialize)]
    struct Document<'a> {
        label: &'a ResourceLabel,
        revision: Blake3Digest,
        #[serde(flatten)]
        fragment: &'a ManualFragment,
    }
    manual
        .select(section)?
        .iter()
        .map(|fragment| {
            let document = Document {
                label: manual.label(),
                revision: manual.revision(),
                fragment,
            };
            let bytes = serde_json::to_vec(&document).map_err(CapabilityRecordError::from)?;
            let object = store
                .put(&MediaType::JSON, &bytes)
                .map_err(CapabilityRecordError::from)?;
            Ok(object.meta.object_ref())
        })
        .collect()
}

impl RequestPreamble {
    /// Resolve a single literal fragment from the original Agent Skills
    /// catalog. A winner omitted for space remains addressable. An ineligible
    /// or unknown source is absent. The reference retains the complete
    /// original manifest and the catalog preserves its origin and boundary.
    ///
    /// # Errors
    ///
    /// An unavailable or inconsistent recorded catalog or manual is an error.
    pub fn imported_manual(
        &self,
        store: &dyn ObjectStore,
        name: &SkillName,
    ) -> Result<Option<Available>, ManualBindingError> {
        Ok(self
            .imported_guidance(store, name)?
            .map(|(origin, _)| origin))
    }

    pub(super) fn imported_guidance(
        &self,
        store: &dyn ObjectStore,
        name: &SkillName,
    ) -> Result<Option<(Available, Manual)>, ManualBindingError> {
        let Some(reference) = self.skill_catalog_ref() else {
            return Ok(None);
        };
        let catalog: Snapshot = read_stored_object(store, reference)?;
        let Some(origin) = catalog.package(name) else {
            return Ok(None);
        };
        let manual = read_manual(store, origin.manual_ref)?;
        if manual.name != origin.name.as_str() || manual.description != origin.description {
            return Err(ManualBindingError::Inconsistent);
        }
        Ok(Some((origin.clone(), manual)))
    }
}
