//! Static, bounded discovery of host-selected native packages (#1579).
//!
//! A manifest replaces the three conventional exports. Only source files
//! and explicitly declared private assets are captured. An inventory owns
//! their bytes, so registration never has to reopen a path from a manifest.
//! The host must perform discovery off async workers.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use verona_types::{
    AbsolutePath, ByteSize, ConfigRoot,
    resource::{
        LabelError, PackagePath, ResourceKind, ResourceLabel, ResourceName, ResourcePackage,
        ResourceRef, ResourceRoot,
    },
};

use crate::{
    boundary::{DiscoveryGate, PathBoundary},
    resources::{BindingError, Export, ResourceAlias, ResourceBindings},
};

mod capture;
#[cfg(test)]
mod tests;

const MANIFEST: &str = "package.yaml";
const WORKSPACE: &str = "workspace";
const CONVENTIONS: [(&str, &str, ResourceKind); 3] = [
    ("MANUAL.md", "manual", ResourceKind::Manual),
    ("COMMAND.md", "command", ResourceKind::Command),
    ("tool.yaml", "tool", ResourceKind::Tool),
];

const MAX_ENTRIES: usize = 256;
const MAX_FILES: usize = 512;
const MAX_DEPTH: usize = 16;
const MAX_BYTES: ByteSize = ByteSize::from_mib(32);
const FILE_LIMIT: ByteSize = ByteSize::from_mib(8);
const MANIFEST_LIMIT: ByteSize = ByteSize::from_kib(64);

/// A failed scan never publishes a partial inventory.
#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    /// An operating system error, including a refused discovery check.
    #[error("cannot access native package")]
    Io(#[from] io::Error),
    /// A source failed to supply an absolute provenance path.
    #[error(transparent)]
    Directory(#[from] verona_types::NotAbsolute),
    /// A logical package or resource name is malformed.
    #[error(transparent)]
    Label(#[from] LabelError),
    /// Registration failed.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// A filename is absolute or has an unsafe component.
    #[error("invalid package-relative filename")]
    FileName,
    /// A source is missing or the selected directory is not a package.
    #[error("missing package or declared source")]
    Missing,
    /// A package marker lies between this package and a declared file.
    #[error("a source crosses a nested package boundary")]
    Nested,
    /// A file or link leaves the chosen directory.
    #[error("a native resource leaves its package or source root")]
    Outside,
    /// A stored package does not match the recorded source decision.
    #[error("inconsistent native package provenance")]
    Provenance,
    /// The path passed through too many symlinks.
    #[error(transparent)]
    Links(#[from] verona_types::links::TooManyLinks),
    /// The selected object is not a regular file or expected directory.
    #[error("unsupported package file type")]
    FileType,
    /// A file changed between resolution, open and capture.
    #[error("package changed during capture")]
    Changed,
    /// A static resource budget was exceeded.
    #[error("native package discovery limit exceeded")]
    Limit,
    /// The manifest is malformed. Parser messages may contain private data.
    #[error("invalid package manifest")]
    Manifest,
    /// An unknown manifest version cannot be interpreted.
    #[error("unsupported package manifest version")]
    Version,
    /// A package or private asset was declared twice.
    #[error("duplicate package or asset")]
    Duplicate,
    /// The special project root always needs the scheduler's read policy.
    #[error("workspace requires a project package source")]
    Workspace,
    /// A platform without a checked file open cannot supply native packages.
    #[error("native package capture is unavailable on this platform")]
    Unsupported,
}

verona_types::validated_string! {
    /// A portable package-relative filename, distinct from a logical label.
    pub struct PackageFile(String);
    error = PackageError;
    validate = check_file;
}

fn check_file(value: &str) -> Result<(), PackageError> {
    if value.contains(['\\', ':'])
        || value.chars().any(char::is_control)
        || value.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(PackageError::FileName);
    }
    if value.len() > 1024 || value.split('/').count() > MAX_DEPTH {
        return Err(PackageError::Limit);
    }
    Ok(())
}

/// Which directories a host makes eligible. Never search recursively.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Candidates {
    /// Inspect immediate, non-hidden subdirectories only.
    Immediate,
    /// Require each named package. Nested packages need an explicit manifest.
    Named(Vec<PackagePath>),
}

/// Source provenance decided by the host before any manifest is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageOrigin {
    /// Installation or other host-approved root.
    Host,
    /// Enabled checkout content subject to project discovery policy.
    Project,
}

/// The source decision at discovery time (#1580). A saved decision is
/// evidence, never permission to reopen a directory or launch a program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageProvenance {
    /// Absolute host boundary when discovery ran.
    pub boundary: AbsolutePath,
    /// Policy used to admit files under this boundary.
    pub origin: PackageOrigin,
    /// The candidate selection, with explicit paths in logical order.
    pub candidates: Candidates,
}

/// A package retrieved from immutable objects for reconstruction.
pub struct CapturedPackage {
    /// The previously selected label prefix.
    pub id: ResourcePackage,
    /// Where the host found the package, for provenance only.
    pub directory: AbsolutePath,
    /// Inputs, including the manifest if there was one.
    pub files: BTreeMap<PackageFile, Arc<[u8]>>,
}

impl fmt::Debug for CapturedPackage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedPackage")
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

/// A source under a host-chosen boundary. A checkout never names its root
/// or supplies its own visibility check.
pub struct PackageSource<'a> {
    name: ResourceRoot,
    boundary: PathBoundary,
    candidates: Candidates,
    gate: Option<&'a DiscoveryGate<'a>>,
}

impl fmt::Debug for PackageSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackageSource")
            .field("name", &self.name)
            .field("origin", &self.origin())
            .finish_non_exhaustive()
    }
}

impl<'a> PackageSource<'a> {
    /// Bind a host-approved directory. Use [`Self::project`] for a checkout.
    ///
    /// # Errors
    ///
    /// Rejects the reserved `workspace` name and an unresolvable directory.
    pub fn host(
        name: ResourceRoot,
        directory: &AbsolutePath,
        candidates: Candidates,
    ) -> Result<Self, PackageError> {
        if name.as_str() == WORKSPACE {
            return Err(PackageError::Workspace);
        }
        let boundary = PathBoundary::resolve(directory.as_path())?;
        if !fs::symlink_metadata(boundary.path())?.is_dir() {
            return Err(PackageError::FileType);
        }
        Ok(Self {
            name,
            boundary,
            candidates,
            gate: None,
        })
    }

    /// Bind `workspace` inside the actual config root. The host supplies the
    /// same read policy it uses for other project discovery.
    ///
    /// # Errors
    ///
    /// Rejects an absent, disallowed or escaping directory.
    pub fn project(
        project: &ConfigRoot,
        directory: &PackageFile,
        candidates: Candidates,
        gate: &'a DiscoveryGate<'a>,
    ) -> Result<Self, PackageError> {
        let checkout = PathBoundary::resolve(project.as_path())?;
        let path = checkout.path().as_path().join(directory.as_str());
        let boundary = capture::directory(&checkout, &path, Some(gate))?;
        Ok(Self {
            name: ResourceRoot::new(WORKSPACE)?,
            boundary,
            candidates,
            gate: Some(gate),
        })
    }

    fn origin(&self) -> PackageOrigin {
        if self.gate.is_some() {
            PackageOrigin::Project
        } else {
            PackageOrigin::Host
        }
    }
}

/// One explicit reference whose kind must be checked before use.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    /// Target relative to the declaring package or fully qualified.
    pub label: ResourceRef,
    /// What the referring declaration needs.
    pub kind: ResourceKind,
}

/// One resource declared by a manifest or inferred at the candidate root.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    /// The resource's actual kind.
    pub kind: ResourceKind,
    /// Relative file holding the declaration or body.
    pub source: PackageFile,
    /// Private unless the manifest explicitly exports the name.
    #[serde(default)]
    pub public: bool,
    /// References to other resources in the inventory.
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    resources: BTreeMap<ResourceName, Declaration>,
    #[serde(default)]
    assets: Vec<PackageFile>,
}

/// Captured inputs. Only explicit supporting files have a private file
/// identity. Access to an export does not expose the other files to a model.
#[derive(Clone)]
pub struct Package {
    directory: AbsolutePath,
    origin: PackageOrigin,
    resources: BTreeMap<ResourceName, Declaration>,
    assets: BTreeSet<PackageFile>,
    files: BTreeMap<PackageFile, Arc<[u8]>>,
}

impl fmt::Debug for Package {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Package")
            .field("origin", &self.origin)
            .field("resources", &self.resources.len())
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl Package {
    /// Original location, for provenance only. Never reopen it for a call.
    #[must_use]
    pub const fn directory(&self) -> &AbsolutePath {
        &self.directory
    }

    /// Which host policy admitted the package.
    #[must_use]
    pub const fn origin(&self) -> PackageOrigin {
        self.origin
    }

    /// Public and private targets, in logical name order.
    #[must_use]
    pub const fn resources(&self) -> &BTreeMap<ResourceName, Declaration> {
        &self.resources
    }

    /// Exact manifest, sources and assets in relative name order.
    #[must_use]
    pub const fn files(&self) -> &BTreeMap<PackageFile, Arc<[u8]>> {
        &self.files
    }

    /// Supporting bytes explicitly named in the asset list. A captured
    /// manifest or declaration is not implicitly a supporting file.
    #[must_use]
    pub fn asset(&self, file: &PackageFile) -> Option<&[u8]> {
        self.assets.get(file)?;
        self.files.get(file).map(AsRef::as_ref)
    }

    /// The captured source of a target already resolved by the host.
    #[must_use]
    pub fn source(&self, name: &ResourceName) -> Option<&[u8]> {
        self.files
            .get(&self.resources.get(name)?.source)
            .map(AsRef::as_ref)
    }
}

/// A complete, validated selection of packages under registered roots.
#[derive(Clone, Debug)]
pub struct PackageInventory {
    roots: BTreeMap<ResourceRoot, PackageProvenance>,
    packages: BTreeMap<ResourcePackage, Package>,
}

impl PackageInventory {
    /// Inventory layout used by the core writer and bundle traversal.
    pub const SNAPSHOT_VERSION: u8 = 1;

    /// Maximum total size of file captures in one inventory.
    pub const MAX_CAPTURE_BYTES: ByteSize = MAX_BYTES;

    /// Scan each named root once. All limits apply across the entire scan.
    ///
    /// # Errors
    ///
    /// A failed directory, manifest, source or budget check aborts the scan.
    pub fn discover(sources: &[PackageSource<'_>]) -> Result<Self, PackageError> {
        let mut roots = BTreeMap::new();
        let mut packages = BTreeMap::new();
        let mut budget = Budget::default();
        for source in sources {
            let mut selection = source.candidates.clone();
            if let Candidates::Named(paths) = &mut selection {
                paths.sort_unstable();
            }
            let decision = PackageProvenance {
                boundary: AbsolutePath::try_from(source.boundary.path().as_path().to_owned())?,
                origin: source.origin(),
                candidates: selection,
            };
            if roots.insert(source.name.clone(), decision).is_some() {
                return Err(BindingError::DuplicateRoot.into());
            }
            for path in candidates(source, &mut budget)? {
                let id = ResourcePackage {
                    root: source.name.clone(),
                    path,
                };
                let Some(package) = scan(source, &id.path, &mut budget)? else {
                    continue;
                };
                if packages.insert(id, package).is_some() {
                    return Err(PackageError::Duplicate);
                }
            }
        }
        Ok(Self { roots, packages })
    }

    /// Rebuild from immutable bytes. Use the same manifest and convention
    /// rules as discovery, without consulting the recorded source paths.
    ///
    /// # Errors
    ///
    /// Rejects inconsistent provenance, missing or extra files, duplicate
    /// packages, malformed declarations or a snapshot over the discovery limits.
    pub fn restore(
        roots: BTreeMap<ResourceRoot, PackageProvenance>,
        captured: impl IntoIterator<Item = CapturedPackage>,
    ) -> Result<Self, PackageError> {
        let mut packages = BTreeMap::new();
        let mut budget = Budget::default();
        for (name, source) in &roots {
            if (name.as_str() == WORKSPACE) != (source.origin == PackageOrigin::Project) {
                return Err(PackageError::Workspace);
            }
        }
        for CapturedPackage {
            id,
            directory,
            mut files,
        } in captured
        {
            let source = roots.get(&id.root).ok_or(BindingError::UnknownRoot)?;
            // Discovery admits real directories only. Check that exact
            // spelling offline, without opening a path from the snapshot.
            if directory.as_path().as_os_str()
                != source.boundary.as_path().join(id.path.as_str()).as_os_str()
                || matches!(source.candidates, Candidates::Immediate)
                    && id.path.as_str().contains('/')
            {
                return Err(PackageError::Provenance);
            }
            if packages.len() >= MAX_ENTRIES || id.path.as_str().split('/').count() > MAX_DEPTH {
                return Err(PackageError::Limit);
            }
            let package = collect(&id.path, directory, source.origin, |name, limit| {
                let Some(bytes) = files.remove(name) else {
                    return Ok(None);
                };
                let size = ByteSize::from_len(bytes.len()).get();
                if size > budget.remaining(limit)? {
                    return Err(PackageError::Limit);
                }
                budget.charge(size);
                Ok(Some(bytes))
            })?
            .ok_or(PackageError::Missing)?;
            if !files.is_empty() || packages.insert(id, package).is_some() {
                return Err(PackageError::Duplicate);
            }
        }
        // Every named candidate is required at discovery. Comparing in
        // canonical order also rejects duplicates and unsorted selections.
        for (name, source) in &roots {
            if let Candidates::Named(expected) = &source.candidates
                && packages
                    .keys()
                    .filter(|id| &id.root == name)
                    .map(|id| &id.path)
                    .ne(expected)
            {
                return Err(PackageError::Provenance);
            }
        }
        Ok(Self { roots, packages })
    }

    /// Original source decisions, including roots that had no packages.
    #[must_use]
    pub const fn roots(&self) -> &BTreeMap<ResourceRoot, PackageProvenance> {
        &self.roots
    }

    /// Register this inventory's exports and reserve built-in aliases.
    ///
    /// # Errors
    ///
    /// Reports any conflict encountered while indexing the exports.
    pub fn bindings(
        &self,
        protected: impl IntoIterator<Item = ResourceAlias>,
    ) -> Result<ResourceBindings, BindingError> {
        let exports = self.packages.iter().flat_map(|(id, package)| {
            package.resources.iter().map(move |(name, declaration)| {
                (
                    id.label(name.clone()),
                    Export {
                        kind: declaration.kind,
                        public: declaration.public,
                    },
                )
            })
        });
        ResourceBindings::new(self.roots.keys().cloned(), exports, protected)
    }

    /// The selected packages in deterministic order.
    #[must_use]
    pub const fn packages(&self) -> &BTreeMap<ResourcePackage, Package> {
        &self.packages
    }

    /// Captured bytes for an already resolved label.
    #[must_use]
    pub fn source(&self, label: &ResourceLabel) -> Option<&[u8]> {
        self.packages.get(&label.package)?.source(&label.name)
    }
}

#[derive(Default)]
struct Budget {
    entries: usize,
    files: usize,
    bytes: u64,
}

impl Budget {
    fn remaining(&self, limit: ByteSize) -> Result<u64, PackageError> {
        if self.files >= MAX_FILES {
            return Err(PackageError::Limit);
        }
        Ok(limit.get().min(MAX_BYTES.get() - self.bytes))
    }

    fn charge(&mut self, size: u64) {
        self.files += 1;
        self.bytes += size;
    }
}

fn candidates(
    source: &PackageSource<'_>,
    budget: &mut Budget,
) -> Result<Vec<PackagePath>, PackageError> {
    let mut paths = Vec::new();
    match &source.candidates {
        Candidates::Named(named) => {
            if named.len() > MAX_ENTRIES - budget.entries {
                return Err(PackageError::Limit);
            }
            budget.entries += named.len();
            paths.clone_from(named);
        }
        Candidates::Immediate => {
            for entry in fs::read_dir(source.boundary.path())? {
                budget.entries += 1;
                if budget.entries > MAX_ENTRIES {
                    return Err(PackageError::Limit);
                }
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_str().ok_or(PackageError::FileName)?;
                if name.starts_with('.') {
                    continue;
                }
                let kind = entry.file_type()?;
                if kind.is_dir() || kind.is_symlink() {
                    paths.push(PackagePath::new(name)?);
                }
            }
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

fn scan(
    source: &PackageSource<'_>,
    path: &PackagePath,
    budget: &mut Budget,
) -> Result<Option<Package>, PackageError> {
    if path.as_str().split('/').count() > MAX_DEPTH {
        return Err(PackageError::Limit);
    }
    let candidate = source.boundary.path().as_path().join(path.as_str());
    let boundary = capture::directory(&source.boundary, &candidate, source.gate)?;
    let directory = AbsolutePath::try_from(boundary.path().as_path().to_owned())?;
    let package = collect(path, directory, source.origin(), |name, limit| {
        capture::read(&boundary, name, source.gate, budget, limit)
    })?;
    if package.is_none() && matches!(source.candidates, Candidates::Named(_)) {
        return Err(PackageError::Missing);
    }
    Ok(package)
}

fn collect(
    path: &PackagePath,
    directory: AbsolutePath,
    origin: PackageOrigin,
    mut read: impl FnMut(&PackageFile, ByteSize) -> Result<Option<Arc<[u8]>>, PackageError>,
) -> Result<Option<Package>, PackageError> {
    let mut package = Package {
        directory,
        origin,
        resources: BTreeMap::new(),
        assets: BTreeSet::new(),
        files: BTreeMap::new(),
    };
    let manifest = PackageFile::new(MANIFEST)?;
    if let Some(bytes) = read(&manifest, MANIFEST_LIMIT)? {
        let declaration = parse_manifest(&bytes)?;
        package.files.insert(manifest, bytes);
        for file in declaration.assets {
            if !package.assets.insert(file) {
                return Err(PackageError::Duplicate);
            }
        }
        let mut wanted = package.assets.clone();
        wanted.extend(
            declaration
                .resources
                .values()
                .map(|resource| resource.source.clone()),
        );
        for file in wanted {
            if file.as_str() == MANIFEST {
                return Err(PackageError::Duplicate);
            }
            let bytes = read(&file, FILE_LIMIT)?.ok_or(PackageError::Missing)?;
            package.files.insert(file, bytes);
        }
        package.resources = declaration.resources;
    } else if !path.as_str().contains('/') {
        for (file, name, kind) in CONVENTIONS {
            let source = PackageFile::new(file)?;
            if let Some(bytes) = read(&source, FILE_LIMIT)? {
                package.files.insert(source.clone(), bytes);
                package.resources.insert(
                    ResourceName::new(name)?,
                    Declaration {
                        kind,
                        source,
                        public: true,
                        dependencies: Vec::new(),
                    },
                );
            }
        }
        if package.resources.is_empty() {
            return Ok(None);
        }
    }
    if package.resources.is_empty() {
        return Err(PackageError::Missing);
    }
    Ok(Some(package))
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest, PackageError> {
    let manifest: Manifest = decode_manifest(bytes)?;
    if manifest.version != 1 {
        return Err(PackageError::Version);
    }
    Ok(manifest)
}

/// Decode one native YAML declaration under the package manifest limits.
/// Use a typed, closed declaration and check its version at the caller.
///
/// # Errors
///
/// Refuses invalid UTF-8, input over 64 KiB, duplicate keys, aliases, merge
/// keys, unsupported tags and malformed declarations without quoting content.
pub fn decode_manifest<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, PackageError> {
    if ByteSize::from_len(bytes.len()) > MANIFEST_LIMIT {
        return Err(PackageError::Limit);
    }
    let options = serde_saphyr::options! {
        merge_keys: serde_saphyr::MergeKeyPolicy::Error,
        alias_limits: serde_saphyr::alias_limits! { max_total_replayed_events: 0 },
        reject_unsupported_tags: true,
        strict_booleans: true,
        with_snippet: false,
    };
    // A parser error can quote the manifest, including private asset names.
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(PackageError::Manifest);
    };
    // Keep YAML values and fragments out of both Display and the source chain.
    let Ok(manifest) = serde_saphyr::from_str_with_options::<T>(text, options) else {
        return Err(PackageError::Manifest);
    };
    Ok(manifest)
}
