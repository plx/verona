//! The immutable host inventory selected by an epoch (#1580).
//!
//! The index is a dependency of the preamble, and thus of each invocation
//! that used it (spec 4.3 and 13.1). Only that object's references may supply
//! a file on replay. Current authorization is a separate check at dispatch.

use super::{Graph, GraphError, PreparedPackages};
use crate::{
    controls::{SettingsError, read_stored_object},
    prepare::RequestPreamble,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};
use verona_config::{
    packages::{CapturedPackage, PackageError, PackageFile, PackageInventory, PackageProvenance},
    resources::{BindingError, ResourceAlias},
};
use verona_model::{id::ObjectRef, invocation::InvocationInput};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_types::{
    Blake3Digest, ByteSize, MediaType,
    resource::{ResourceKind, ResourceLabel, ResourceName, ResourcePackage, ResourceRoot},
};

const VERSION: u8 = PackageInventory::SNAPSHOT_VERSION;

/// An implementation selected by the host for one tool declaration.
/// Fixed arguments are public package data. Never include credentials.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PackageImplementation {
    /// In-process implementation with an explicit build identity.
    Builtin {
        /// Digest identifying the installed build.
        build: Blake3Digest,
    },
    /// A declared asset for one specific platform and runtime.
    Executable {
        /// File inside the captured package.
        file: PackageFile,
        /// Literal arguments, independent of model input.
        arguments: Vec<String>,
        /// Operating system of this selection.
        platform: ResourceName,
        /// Selected CPU architecture.
        architecture: ResourceName,
        /// Content identity of the selected runtime.
        runtime: Blake3Digest,
    },
}

impl fmt::Debug for PackageImplementation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin { .. } => f.write_str("Builtin"),
            Self::Executable { .. } => f.write_str("Executable"),
        }
    }
}

/// A registration could not be bound or the recorded binding was unavailable.
#[derive(Debug, thiserror::Error)]
pub enum FreezeError {
    /// The object store could not supply or persist the exact bytes.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// A preamble or its index could not be read.
    #[error(transparent)]
    Record(#[from] SettingsError),
    /// Encoding an index or revision failed.
    #[error("cannot encode native package inventory")]
    Encode(#[from] serde_json::Error),
    /// The saved inputs are inconsistent.
    #[error(transparent)]
    Package(#[from] PackageError),
    /// An alias could not be restored.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// Dependencies could not be resolved.
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// More than one implementation, a missing input or an invalid binding.
    #[error("expected one valid implementation for a declared tool")]
    Implementation,
    /// The preamble already selects a package snapshot.
    #[error("this preamble already has a package index")]
    AlreadyPinned,
    /// A recorded revision, dependency or format version is inconsistent.
    #[error("inconsistent native package snapshot")]
    Invalid,
}

/// A prepared inventory bound to its dependency graph and host selections.
/// Retain this value while processing a response. A refresh of the source
/// registration cannot change its content.
#[derive(Clone, Debug)]
pub struct FrozenPackages {
    prepared: PreparedPackages,
    implementations: BTreeMap<ResourceLabel, PackageImplementation>,
    revisions: BTreeMap<ResourcePackage, Blake3Digest>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u8,
    roots: BTreeMap<ResourceRoot, PackageProvenance>,
    protected: BTreeSet<ResourceAlias>,
    aliases: Vec<(ResourceAlias, ResourceLabel)>,
    packages: Vec<Record>,
    dependencies: BTreeMap<ResourceLabel, BTreeSet<ResourceLabel>>,
    implementations: BTreeMap<ResourceLabel, PackageImplementation>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    id: ResourcePackage,
    directory: verona_types::AbsolutePath,
    revision: Blake3Digest,
    files: BTreeMap<PackageFile, ObjectRef>,
}

impl PreparedPackages {
    /// Bind a host selection without consulting live files. Tools without an
    /// implementation remain available for inspection only.
    ///
    /// # Errors
    ///
    /// Refuses ambiguous or invalid selections and missing executables.
    pub fn freeze(
        &self,
        selected: impl IntoIterator<Item = (ResourceLabel, PackageImplementation)>,
    ) -> Result<FrozenPackages, FreezeError> {
        let mut implementations = BTreeMap::new();
        for (label, implementation) in selected {
            let package = self
                .inventory
                .packages()
                .get(&label.package)
                .ok_or(FreezeError::Implementation)?;
            if package
                .resources()
                .get(&label.name)
                .is_none_or(|d| d.kind != ResourceKind::Tool)
            {
                return Err(FreezeError::Implementation);
            }
            if let PackageImplementation::Executable {
                file, arguments, ..
            } = &implementation
                && (package.asset(file).is_none()
                    || arguments.len() > 64
                    || arguments
                        .iter()
                        .any(|arg| arg.len() > 4096 || arg.contains('\0')))
            {
                return Err(FreezeError::Implementation);
            }
            if implementations.insert(label, implementation).is_some() {
                return Err(FreezeError::Implementation);
            }
        }
        let mut revisions = BTreeMap::new();
        for id in &self.graph.order {
            let package = &self.inventory.packages()[id];
            let mut input = b"verona.package.v1\0".to_vec();
            frame(&mut input, id)?;
            for (name, bytes) in package.files() {
                frame(&mut input, &("file", name, Blake3Digest::of(bytes)))?;
            }
            for (name, resource) in package.resources() {
                let owner = id.label(name.clone());
                frame(
                    &mut input,
                    &(
                        "resource",
                        name,
                        resource.kind,
                        &resource.source,
                        resource.public,
                    ),
                )?;
                if let Some(implementation) = implementations.get(&owner) {
                    frame(&mut input, &("implementation", implementation))?;
                }
                for target in &self.graph.links[&owner] {
                    let revision = if target.package == *id {
                        None
                    } else {
                        Some(revisions.get(&target.package).ok_or(FreezeError::Invalid)?)
                    };
                    frame(&mut input, &("dependency", target, revision))?;
                }
            }
            revisions.insert(id.clone(), Blake3Digest::of(&input));
        }
        Ok(FrozenPackages {
            prepared: self.clone(),
            implementations,
            revisions,
        })
    }
}

/// All collections in a frame are ordered. Length prefixes delimit fields
/// even when filenames or arguments include punctuation.
fn frame(input: &mut Vec<u8>, value: &impl Serialize) -> Result<(), FreezeError> {
    let encoded = serde_json::to_vec(value)?;
    input.extend(ByteSize::from_len(encoded.len()).get().to_le_bytes());
    input.extend(encoded);
    Ok(())
}

impl FrozenPackages {
    /// The registration as it was when captured.
    #[must_use]
    pub const fn prepared(&self) -> &PreparedPackages {
        &self.prepared
    }

    /// The digest of the package and all transitive dependencies.
    #[must_use]
    pub fn revision(&self, id: &ResourcePackage) -> Option<Blake3Digest> {
        self.revisions.get(id).copied()
    }

    /// The selected executable or built-in identity, if one was bound.
    #[must_use]
    pub fn implementation(&self, label: &ResourceLabel) -> Option<&PackageImplementation> {
        self.implementations.get(label)
    }

    /// Resolved direct dependencies of a registered resource.
    #[must_use]
    pub fn dependencies(&self, owner: &ResourceLabel) -> Option<&BTreeSet<ResourceLabel>> {
        self.prepared.graph.links.get(owner)
    }

    // Use the store's content addressing to bind a registration before any
    // object writes. Both paths serialize precisely the same ordered index.
    pub(crate) fn index_ref(&self) -> Result<ObjectRef, FreezeError> {
        Ok(ObjectRef::of(
            &self.index_bytes(|bytes| Ok(ObjectRef::of(bytes)))?,
        ))
    }

    fn store(&self, store: &dyn ObjectStore) -> Result<ObjectRef, FreezeError> {
        let bytes = self.index_bytes(|bytes| {
            Ok(store
                .put(&MediaType::OCTET_STREAM, bytes)?
                .meta
                .object_ref())
        })?;
        Ok(store.put(&MediaType::JSON, &bytes)?.meta.object_ref())
    }

    fn index_bytes(
        &self,
        reference: impl Fn(&[u8]) -> Result<ObjectRef, ObjectError>,
    ) -> Result<Vec<u8>, FreezeError> {
        let mut packages = Vec::new();
        for (id, package) in self.prepared.inventory.packages() {
            let mut files = BTreeMap::new();
            for (name, bytes) in package.files() {
                files.insert(name.clone(), reference(bytes)?);
            }
            packages.push(Record {
                id: id.clone(),
                directory: package.directory().clone(),
                revision: self.revisions[id],
                files,
            });
        }
        let index = Index {
            version: VERSION,
            roots: self.prepared.inventory.roots().clone(),
            protected: self.prepared.bindings.protected().clone(),
            aliases: self
                .prepared
                .bindings
                .aliases()
                .map(|(alias, label)| (alias.clone(), label.clone()))
                .collect(),
            packages,
            dependencies: self.prepared.graph.links.clone(),
            implementations: self.implementations.clone(),
        };
        Ok(serde_json::to_vec(&index)?)
    }

    /// Recover the exact catalog of the invocation that generated a call.
    /// An epoch without packages returns `None`.
    ///
    /// # Errors
    ///
    /// Returns the original read error for a missing or corrupt object.
    /// Refuses an inconsistent index without any fallback to current files.
    pub fn for_invocation(
        store: &dyn ObjectStore,
        input: &InvocationInput,
    ) -> Result<Option<Self>, FreezeError> {
        let preamble: RequestPreamble = read_stored_object(store, input.preamble_ref)?;
        preamble.load_packages(store)
    }

    fn restore(store: &dyn ObjectStore, reference: ObjectRef) -> Result<Self, FreezeError> {
        let index: Index = read_stored_object(store, reference)?;
        if index.version != VERSION {
            return Err(FreezeError::Invalid);
        }
        let mut revisions = BTreeMap::new();
        let mut captures = Vec::new();
        let mut remaining = PackageInventory::MAX_CAPTURE_BYTES.get();
        for package in index.packages {
            let mut files = BTreeMap::new();
            for (name, object) in package.files {
                let bytes = store.get(object.as_digest())?.bytes;
                remaining = remaining
                    .checked_sub(ByteSize::from_len(bytes.len()).get())
                    .ok_or(PackageError::Limit)?;
                files.insert(name, Arc::from(bytes));
            }
            revisions.insert(package.id.clone(), package.revision);
            captures.push(CapturedPackage {
                id: package.id,
                directory: package.directory,
                files,
            });
        }
        let inventory = PackageInventory::restore(index.roots, captures)?;
        let bindings = inventory
            .bindings(index.protected)?
            .with_aliases(index.aliases)?;
        let graph = Graph::resolve(&inventory, &bindings)?;
        let frozen = PreparedPackages {
            inventory,
            bindings,
            graph,
        }
        .freeze(index.implementations)?;
        if frozen.revisions != revisions || frozen.prepared.graph.links != index.dependencies {
            return Err(FreezeError::Invalid);
        }
        Ok(frozen)
    }
}

impl RequestPreamble {
    /// Persist immutable package inputs and select them for this epoch. The
    /// provider receives only definitions and guidance separately offered.
    ///
    /// # Errors
    ///
    /// Refuses replacement or a failed write. The preamble stays unchanged.
    pub fn pin_packages(
        &mut self,
        store: &dyn ObjectStore,
        frozen: &FrozenPackages,
    ) -> Result<ObjectRef, FreezeError> {
        if self.package_index_ref.is_some() {
            return Err(FreezeError::AlreadyPinned);
        }
        let reference = frozen.store(store)?;
        self.package_index_ref = Some(reference);
        Ok(reference)
    }

    /// The immutable package index of this epoch, if selected.
    #[must_use]
    pub const fn package_index_ref(&self) -> Option<ObjectRef> {
        self.package_index_ref
    }

    /// Read only the package index of this preamble and its stored inputs.
    ///
    /// # Errors
    ///
    /// Refuses missing, corrupt or inconsistent records.
    pub fn load_packages(
        &self,
        store: &dyn ObjectStore,
    ) -> Result<Option<FrozenPackages>, FreezeError> {
        self.package_index_ref
            .map(|index| FrozenPackages::restore(store, index))
            .transpose()
    }
}
