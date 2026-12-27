//! Host-selected native package roots and atomic refresh (#1579), with
//! lookup of declared dependencies (#1580).
//!
//! Only the embedding host enables a source. The project selection is
//! relative to its config root and always uses the scheduler's read policy.

mod graph;
mod snapshot;

use graph::Graph;
pub use graph::GraphError;
pub use snapshot::{FreezeError, FrozenPackages, PackageImplementation};

use verona_config::{
    packages::{Candidates, PackageError, PackageFile, PackageInventory, PackageSource},
    resources::{BindingError, ResourceAlias, ResourceBindings},
};
use verona_exec::env::Roots;
use verona_types::{
    AbsolutePath, ConfigRoot,
    resource::{ResourceKind, ResourceLabel, ResourceRef, ResourceRoot},
};

use crate::scheduler::{InstructionError, SchedulerConfig};

/// A requested dependency was unavailable in the captured package graph.
#[derive(Debug, thiserror::Error)]
pub enum DependencyError {
    /// The owner or target is missing, private or of the wrong kind.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// The owner's revision does not cover this external dependency.
    #[error("cross-package dependency is undeclared")]
    Undeclared,
}

/// The host could not prepare the requested set of packages.
#[derive(Debug, thiserror::Error)]
pub enum RegistrationError {
    /// Declared dependencies did not form a valid graph.
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// The project read policy could not be prepared.
    #[error("cannot check project package visibility")]
    Policy(#[from] InstructionError),
    /// A source was unavailable or its contents invalid.
    #[error(transparent)]
    Package(#[from] PackageError),
    /// A selected alias conflicted or its export was unavailable.
    #[error(transparent)]
    Binding(#[from] BindingError),
}

/// Static registration inputs. The default enables no discovery.
#[derive(Clone, Debug, Default)]
pub struct PackagePlan {
    /// Named installation and user sources, with their exact boundaries.
    pub hosts: Vec<(ResourceRoot, AbsolutePath, Candidates)>,
    /// An enabled source beneath the config root, if any.
    pub workspace: Option<(PackageFile, Candidates)>,
    /// Names reserved by the host, including unavailable built-ins.
    pub protected: Vec<ResourceAlias>,
    /// Explicit host decisions, checked together without precedence by order.
    pub aliases: Vec<(ResourceAlias, ResourceLabel)>,
}

impl PackagePlan {
    /// Capture the selected files and bind the exports. Call off async workers.
    ///
    /// # Errors
    ///
    /// Rejects a failed policy check, invalid source or conflicting binding.
    pub fn prepare(
        &self,
        scheduler: &SchedulerConfig,
        project: &ConfigRoot,
        roots: &Roots,
    ) -> Result<PreparedPackages, RegistrationError> {
        let gate;
        let mut sources = Vec::new();
        for (name, directory, candidates) in &self.hosts {
            sources.push(PackageSource::host(
                name.clone(),
                directory,
                candidates.clone(),
            )?);
        }
        if let Some((directory, candidates)) = &self.workspace {
            gate = scheduler.discovery_gate(project, roots)?;
            sources.push(PackageSource::project(
                project,
                directory,
                candidates.clone(),
                &gate,
            )?);
        }
        let inventory = PackageInventory::discover(&sources)?;
        let bindings = inventory
            .bindings(self.protected.iter().cloned())?
            .with_aliases(self.aliases.iter().cloned())?;
        let graph = Graph::resolve(&inventory, &bindings)?;
        Ok(PreparedPackages {
            inventory,
            bindings,
            graph,
        })
    }
}

/// One coherent registration, including the bytes that the names select.
#[derive(Clone, Debug)]
pub struct PreparedPackages {
    inventory: PackageInventory,
    bindings: ResourceBindings,
    graph: Graph,
}

impl PreparedPackages {
    /// The inputs selected by the most recent successful registration.
    #[must_use]
    pub const fn inventory(&self) -> &PackageInventory {
        &self.inventory
    }

    /// The aliases and exports corresponding to this inventory.
    #[must_use]
    pub const fn bindings(&self) -> &ResourceBindings {
        &self.bindings
    }

    /// Resolve a reference from a captured declaration. All local files
    /// belong to one revision. An external export must also be a declared
    /// dependency of this owner so its revision participates in capture.
    ///
    /// # Errors
    ///
    /// Refuses an unavailable or undeclared dependency.
    pub fn resolve_dependency(
        &self,
        owner: &ResourceLabel,
        reference: ResourceRef,
        kind: ResourceKind,
    ) -> Result<ResourceLabel, DependencyError> {
        // Registration includes every declaration, even a leaf with no
        // dependencies. A missing owner cannot see private local exports.
        let links = self.graph.links.get(owner).ok_or(BindingError::Missing)?;
        let target = self
            .bindings
            .resolve(Some(&owner.package), reference, kind)?;
        if owner.package == target.package || links.contains(&target) {
            return Ok(target);
        }
        Err(DependencyError::Undeclared)
    }

    /// Replace both the bytes and the aliases at an explicit update boundary.
    ///
    /// # Errors
    ///
    /// On any [`PackagePlan::prepare`] error, leave this registration intact.
    pub fn refresh(
        &mut self,
        plan: &PackagePlan,
        scheduler: &SchedulerConfig,
        project: &ConfigRoot,
        roots: &Roots,
    ) -> Result<(), RegistrationError> {
        *self = plan.prepare(scheduler, project, roots)?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_failed_project_refresh_preserves_the_earlier_bytes_and_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("packages/guide");
        fs::create_dir_all(&dir).unwrap();
        let manual = dir.join("MANUAL.md");
        fs::write(&manual, "first").unwrap();
        let project = verona_testkit::checkout::config_root(&root);
        let roots = Roots::new(&root).unwrap();
        let scheduler = SchedulerConfig::default();
        let alias = ResourceAlias {
            kind: ResourceKind::Manual,
            name: "intro".parse().unwrap(),
        };
        let target: ResourceLabel = "@workspace//guide:manual".parse().unwrap();
        let mut plan = PackagePlan {
            workspace: Some(("packages".parse().unwrap(), Candidates::Immediate)),
            aliases: vec![(alias.clone(), target.clone())],
            ..PackagePlan::default()
        };
        let mut prepared = plan.prepare(&scheduler, &project, &roots).unwrap();
        fs::write(&manual, "second").unwrap();
        let saved = prepared.clone();
        plan.aliases.push((alias.clone(), target.clone()));
        assert!(matches!(
            prepared.refresh(&plan, &scheduler, &project, &roots),
            Err(RegistrationError::Binding(_))
        ));
        assert_eq!(prepared.bindings().lookup(&alias), Ok(&target));
        assert_eq!(
            prepared.inventory().source(&target),
            Some(b"first".as_slice())
        );
        plan.aliases.truncate(1);
        fs::write(root.join(".veronaignore"), "packages/guide/MANUAL.md\n").unwrap();
        assert!(matches!(
            prepared.refresh(&plan, &scheduler, &project, &roots),
            Err(RegistrationError::Package(PackageError::Io(_)))
        ));
        assert_eq!(
            prepared.inventory().source(&target),
            Some(b"first".as_slice())
        );
        fs::remove_file(root.join(".veronaignore")).unwrap();
        prepared
            .refresh(&plan, &scheduler, &project, &roots)
            .unwrap();
        assert_eq!(
            prepared.inventory().source(&target),
            Some(b"second".as_slice())
        );
        assert_eq!(saved.inventory().source(&target), Some(b"first".as_slice()));
    }
}
