//! Host bindings for native resource references and aliases (#1578).
//!
//! Register exports once. Each scope extends the selected parent's aliases
//! without modifying that parent. The caller supplies the actual referring
//! package only for references inside a declaration. Model-facing aliases
//! always require a public export. Binding conveys no permission to use it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verona_types::resource::{
    LabelError, ResourceKind, ResourceLabel, ResourceName, ResourcePackage, ResourceRef,
    ResourceRoot,
};

/// The part of a resource declaration that participates in name lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Export {
    /// Expected use, independent of the target's spelling.
    pub kind: ResourceKind,
    /// Whether callers outside the package may resolve this name.
    pub public: bool,
}

/// A host-selected name in one namespace. For `/review`, the caller supplies
/// the command kind and the name `review`. Mode selection follows tool lookup.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResourceAlias {
    /// The required kind of the target.
    pub kind: ResourceKind,
    /// The unqualified spelling without caller syntax.
    pub name: ResourceName,
}

/// A failed registration or lookup. Diagnostics never quote declaration text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindingError {
    /// The relative form had no context.
    #[error(transparent)]
    Label(#[from] LabelError),
    /// The host supplied more than one source under a logical root.
    #[error("duplicate resource root")]
    DuplicateRoot,
    /// No host registration for the referenced root.
    #[error("unregistered resource root")]
    UnknownRoot,
    /// A named target was declared twice in one package.
    #[error("duplicate resource declaration")]
    DuplicateExport,
    /// The package has no such target.
    #[error("unknown resource")]
    Missing,
    /// The caller cannot use a package-private name.
    #[error("resource is private to its package")]
    Private,
    /// The export does not satisfy this reference.
    #[error("resource has the wrong kind")]
    WrongKind,
    /// Two bindings use one name in the same namespace.
    #[error("duplicate {0:?} alias {1:.64}")]
    DuplicateAlias(ResourceKind, ResourceName),
    /// A host-reserved name cannot select a different source.
    #[error("protected built-in {0:?} alias {1:.64}")]
    Protected(ResourceKind, ResourceName),
    /// The selected scope does not bind this alias.
    #[error("unknown resource alias")]
    UnknownAlias,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Registry {
    roots: BTreeSet<ResourceRoot>,
    exports: BTreeMap<ResourceLabel, Export>,
    protected: BTreeSet<ResourceAlias>,
}

/// A frozen inventory with one scope's effective alias table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceBindings {
    registry: Arc<Registry>,
    aliases: BTreeMap<ResourceAlias, ResourceLabel>,
}

impl ResourceBindings {
    /// Register host-selected roots, exports and reserved built-in names.
    /// Reserve built-ins even when their tools are currently unavailable.
    ///
    /// # Errors
    ///
    /// Rejects duplicate roots or targets and targets in unknown roots.
    pub fn new(
        roots: impl IntoIterator<Item = ResourceRoot>,
        exports: impl IntoIterator<Item = (ResourceLabel, Export)>,
        protected: impl IntoIterator<Item = ResourceAlias>,
    ) -> Result<Self, BindingError> {
        let mut registered = BTreeSet::new();
        for root in roots {
            if !registered.insert(root) {
                return Err(BindingError::DuplicateRoot);
            }
        }
        let mut declarations = BTreeMap::new();
        for (label, export) in exports {
            if declarations.insert(label, export).is_some() {
                return Err(BindingError::DuplicateExport);
            }
        }
        if declarations
            .keys()
            .any(|label| !registered.contains(&label.package.root))
        {
            return Err(BindingError::UnknownRoot);
        }
        Ok(Self {
            registry: Arc::new(Registry {
                roots: registered,
                exports: declarations,
                protected: protected.into_iter().collect(),
            }),
            aliases: BTreeMap::new(),
        })
    }

    /// Expand the reference, then check visibility before the expected kind.
    ///
    /// # Errors
    ///
    /// Rejects incomplete references, unknown roots or targets, private
    /// targets outside their package and kinds the caller did not request.
    pub fn resolve(
        &self,
        from: Option<&ResourcePackage>,
        reference: ResourceRef,
        expected: ResourceKind,
    ) -> Result<ResourceLabel, BindingError> {
        let label = reference.expand(from)?;
        if !self.registry.roots.contains(&label.package.root) {
            return Err(BindingError::UnknownRoot);
        }
        let export = self
            .registry
            .exports
            .get(&label)
            .ok_or(BindingError::Missing)?;
        if !export.public && Some(&label.package) != from {
            return Err(BindingError::Private);
        }
        if export.kind != expected {
            return Err(BindingError::WrongKind);
        }
        Ok(label)
    }

    /// Add explicit public aliases, atomically. Sorted input gives the same
    /// diagnostic for any enumeration order. A host choosing between sources
    /// passes just its chosen binding. A child can only add fresh names.
    ///
    /// # Errors
    ///
    /// Rejects duplicate or protected names and inaccessible or invalid targets.
    pub fn with_aliases(
        &self,
        bindings: impl IntoIterator<Item = (ResourceAlias, ResourceLabel)>,
    ) -> Result<Self, BindingError> {
        let mut additions: Vec<_> = bindings.into_iter().collect();
        additions.sort_unstable();
        let mut child = self.clone();
        for (alias, target) in additions {
            if self.registry.protected.contains(&alias) && !target.package.root.is_builtin() {
                return Err(BindingError::Protected(alias.kind, alias.name));
            }
            if child.aliases.contains_key(&alias) {
                return Err(BindingError::DuplicateAlias(alias.kind, alias.name));
            }
            let label = self.resolve(None, ResourceRef::Absolute(target), alias.kind)?;
            child.aliases.insert(alias, label);
        }
        Ok(child)
    }

    /// Look up a spelling in the caller's namespace without fallback.
    ///
    /// # Errors
    ///
    /// Returns [`BindingError::UnknownAlias`] for an unbound name.
    pub fn lookup(&self, alias: &ResourceAlias) -> Result<&ResourceLabel, BindingError> {
        self.aliases.get(alias).ok_or(BindingError::UnknownAlias)
    }

    /// Names the host reserves even if the corresponding tool is unavailable.
    #[must_use]
    pub fn protected(&self) -> &BTreeSet<ResourceAlias> {
        &self.registry.protected
    }

    /// The selected bindings in deterministic order for capture.
    pub fn aliases(&self) -> impl Iterator<Item = (&ResourceAlias, &ResourceLabel)> {
        self.aliases.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ResourceKind::{Command, Manual, Tool, View};

    fn label(value: &str) -> ResourceLabel {
        value.parse().unwrap()
    }

    fn alias(kind: ResourceKind, name: &str) -> ResourceAlias {
        ResourceAlias {
            kind,
            name: name.parse().unwrap(),
        }
    }

    fn inventory(reverse: bool) -> ResourceBindings {
        let mut exports = [
            (
                label("@builtin//read:tool"),
                Export {
                    kind: Tool,
                    public: true,
                },
            ),
            (
                label("@user//read:other"),
                Export {
                    kind: Tool,
                    public: true,
                },
            ),
            (
                label("@workspace//read:tool"),
                Export {
                    kind: Tool,
                    public: true,
                },
            ),
            (
                label("@workspace//read:windows"),
                Export {
                    kind: View,
                    public: false,
                },
            ),
            (
                label("@workspace//read:advanced"),
                Export {
                    kind: Manual,
                    public: true,
                },
            ),
            (
                label("@workspace//review:command"),
                Export {
                    kind: Command,
                    public: true,
                },
            ),
        ];
        let mut roots = ["workspace", "user", "builtin"].map(|s| s.parse().unwrap());
        if reverse {
            exports.reverse();
            roots.reverse();
        }
        ResourceBindings::new(roots, exports, [alias(Tool, "read")]).unwrap()
    }

    #[test]
    fn visibility_checks_the_whole_package_before_kind() {
        let table = inventory(false);
        let private = label("@workspace//read:windows");
        let resolve = |from: Option<&ResourcePackage>, text: &str, kind| {
            table.resolve(from, text.parse().unwrap(), kind)
        };
        assert_eq!(
            resolve(Some(&private.package), ":windows", View),
            Ok(private.clone())
        );
        for from in [
            label("@user//read:other"),
            label("@workspace//review:command"),
        ] {
            assert_eq!(
                resolve(Some(&from.package), "@workspace//read:windows", Tool),
                Err(BindingError::Private)
            );
        }
        assert_eq!(
            resolve(Some(&private.package), ":windows", Tool),
            Err(BindingError::WrongKind)
        );
        assert_eq!(
            resolve(None, "//read:tool", Tool),
            Err(BindingError::Label(LabelError::MissingPackage))
        );
        assert_eq!(
            resolve(None, "@other//read:tool", Tool),
            Err(BindingError::UnknownRoot)
        );
        assert_eq!(
            resolve(None, "@user//read:tool", Tool),
            Err(BindingError::Missing)
        );
        assert_eq!(
            resolve(Some(&private.package), "//review:command", Command),
            Ok(label("@workspace//review:command"))
        );
        assert_eq!(
            table.with_aliases([(alias(View, "windows"), private)]),
            Err(BindingError::Private)
        );
    }

    #[test]
    fn builtins_are_reserved_and_aliases_have_typed_namespaces() {
        let table = inventory(false);
        let read = alias(Tool, "read");
        let guide = alias(Manual, "read");
        let builtin = label("@builtin//read:tool");
        let workspace = label("@workspace//read:tool");
        let advanced = label("@workspace//read:advanced");
        assert!(matches!(
            table.with_aliases([(read.clone(), workspace.clone())]),
            Err(BindingError::Protected(..))
        ));
        assert_eq!(
            table.with_aliases([(guide.clone(), workspace)]),
            Err(BindingError::WrongKind)
        );
        let aliases = [
            (read.clone(), builtin.clone()),
            (guide.clone(), advanced.clone()),
        ];
        let bound = table.with_aliases(aliases.clone()).unwrap();
        assert_eq!(
            bound,
            inventory(true)
                .with_aliases(aliases.into_iter().rev())
                .unwrap()
        );
        assert_eq!(bound.lookup(&read), Ok(&builtin));
        assert_eq!(bound.lookup(&guide), Ok(&advanced));
        assert_eq!(
            bound.lookup(&alias(Command, "read")),
            Err(BindingError::UnknownAlias)
        );
    }

    #[test]
    fn siblings_and_rewinds_start_from_the_selected_parent() {
        let review = alias(Command, "review");
        let local = alias(Tool, "local");
        let first = label("@workspace//read:tool");
        let second = label("@user//read:other");
        let base = inventory(false)
            .with_aliases([(review.clone(), label("@workspace//review:command"))])
            .unwrap();
        let left = base.with_aliases([(local.clone(), first.clone())]).unwrap();
        let right = base
            .with_aliases([(local.clone(), second.clone())])
            .unwrap();
        assert_eq!(left.lookup(&review), base.lookup(&review));
        assert_eq!(left.lookup(&local), Ok(&first));
        assert_eq!(right.lookup(&local), Ok(&second));
        let bad = [(local.clone(), first), (local.clone(), second)];
        let error = base.with_aliases(bad.clone()).unwrap_err();
        assert!(matches!(error, BindingError::DuplicateAlias(..)));
        assert_eq!(base.with_aliases(bad.into_iter().rev()).unwrap_err(), error);
        assert_eq!(
            left.with_aliases(right.aliases().map(|(a, t)| (a.clone(), t.clone())))
                .unwrap_err(),
            error
        );
        assert_eq!(base.lookup(&local), Err(BindingError::UnknownAlias));
    }

    #[test]
    fn registration_does_not_pick_a_winner_by_order() {
        let root = ResourceRoot::new("user").unwrap();
        let declaration = (
            label("@user//a:a"),
            Export {
                kind: Tool,
                public: true,
            },
        );
        assert_eq!(
            ResourceBindings::new([root.clone(), root.clone()], [], []),
            Err(BindingError::DuplicateRoot)
        );
        assert_eq!(
            ResourceBindings::new([], [declaration.clone()], []),
            Err(BindingError::UnknownRoot)
        );
        assert_eq!(
            ResourceBindings::new([root], [declaration.clone(), declaration], []),
            Err(BindingError::DuplicateExport)
        );
    }
}
