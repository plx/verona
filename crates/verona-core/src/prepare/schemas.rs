//! Bind a named input, output or context to a captured native schema (#1581).
//! No registration step here reads a live file or looks up a network URI.

use std::fmt;

use verona_config::packages::PackageFile;
use verona_tools::validate::{NativeSchema, NativeSchemaError, SchemaBoundary, SchemaCache};
use verona_types::Blake3Digest;
use verona_types::resource::{ResourceKind, ResourceLabel, ResourcePackage, ResourceRef};

use super::packages::{DependencyError, PreparedPackages};

/// The definition selected by a tool, command or renderer declaration.
#[derive(Clone)]
pub enum SchemaSource<'a> {
    /// An inline JSON document, before any duplicate keys could be lost.
    Inline(&'a [u8]),
    /// An explicit asset in the referring package.
    File(&'a PackageFile),
    /// A schema export in this package or a declared dependency.
    Reference(ResourceRef),
}

impl fmt::Debug for SchemaSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Inline(_) => "Inline",
            Self::File(_) => "File",
            Self::Reference(_) => "Reference",
        })
    }
}

/// Refuse the binding if any of its required inputs cannot be checked.
#[derive(Debug, thiserror::Error)]
pub enum SchemaBindingError {
    /// A label did not resolve to an allowed schema dependency.
    #[error(transparent)]
    Dependency(#[from] DependencyError),
    /// The owner or selected file is absent from the capture.
    #[error("missing captured schema source")]
    MissingSource,
    /// The host could not identify the selected package revision.
    #[error("missing schema package revision")]
    MissingRevision,
    /// The document failed registration at its requested boundary.
    #[error(transparent)]
    Invalid(#[from] NativeSchemaError),
}

impl PreparedPackages {
    /// Bind a named schema of `owner` against the same frozen packages that
    /// provide `revision`. Inline and file contracts have the owner's identity.
    /// A referenced schema has the identity and revision of its own export.
    ///
    /// # Errors
    ///
    /// Refuses invalid or incomplete bindings, including undeclared external
    /// dependencies, missing bytes and unsupported schema features.
    pub fn bind_schema(
        &self,
        cache: &SchemaCache,
        owner: &ResourceLabel,
        boundary: SchemaBoundary,
        source: SchemaSource<'_>,
        revision: impl FnOnce(&ResourcePackage) -> Option<Blake3Digest>,
    ) -> Result<NativeSchema, SchemaBindingError> {
        let inventory = self.inventory();
        let package = inventory
            .packages()
            .get(&owner.package)
            .filter(|package| package.resources().contains_key(&owner.name))
            .ok_or(SchemaBindingError::MissingSource)?;
        let target;
        let (label, document) = match source {
            SchemaSource::Inline(document) => (owner, document),
            SchemaSource::File(file) => {
                let bytes = package
                    .asset(file)
                    .ok_or(SchemaBindingError::MissingSource)?;
                (owner, bytes)
            }
            SchemaSource::Reference(reference) => {
                target = self.resolve_dependency(owner, reference, ResourceKind::Schema)?;
                let bytes = inventory
                    .source(&target)
                    .ok_or(SchemaBindingError::MissingSource)?;
                (&target, bytes)
            }
        };
        let digest = revision(&label.package).ok_or(SchemaBindingError::MissingRevision)?;
        Ok(cache.native(label, digest, boundary, document)?)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use verona_config::packages::Candidates;
    use verona_config::resources::BindingError;
    use verona_exec::env::Roots;

    use super::*;
    use crate::prepare::packages::PackagePlan;
    use crate::scheduler::SchedulerConfig;

    fn captured() -> PreparedPackages {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let tool = root.join("packages/read");
        let shared = root.join("packages/shared");
        fs::create_dir_all(&tool).unwrap();
        fs::create_dir_all(&shared).unwrap();
        fs::write(
            tool.join("package.yaml"),
            r#"
version: 1
resources:
  tool:
    kind: tool
    source: tool.yaml
    dependencies: [{label: "//shared:result", kind: schema}]
  options: {kind: schema, source: args.json}
assets: [file.json]
"#,
        )
        .unwrap();
        fs::write(tool.join("tool.yaml"), "name: read").unwrap();
        for name in ["args.json", "file.json", "undeclared.json"] {
            fs::write(
                tool.join(name),
                r#"{"type":"object","additionalProperties":false}"#,
            )
            .unwrap();
        }
        fs::write(
            shared.join("package.yaml"),
            r"
version: 1
resources:
  result: {kind: schema, source: out.json, public: true}
  private: {kind: schema, source: out.json}
  other: {kind: schema, source: out.json, public: true}
  manual: {kind: manual, source: MANUAL.md, public: true}
",
        )
        .unwrap();
        fs::write(shared.join("out.json"), r#"{"type":"string"}"#).unwrap();
        fs::write(shared.join("MANUAL.md"), "manual").unwrap();
        let plan = PackagePlan {
            workspace: Some(("packages".parse().unwrap(), Candidates::Immediate)),
            ..PackagePlan::default()
        };
        // Drop every live file before registration.
        plan.prepare(
            &SchedulerConfig::default(),
            &verona_testkit::checkout::config_root(&root),
            &Roots::new(&root).unwrap(),
        )
        .unwrap()
    }

    fn reference(text: &str) -> SchemaSource<'static> {
        SchemaSource::Reference(text.parse().unwrap())
    }

    #[test]
    fn local_definitions_and_typed_dependencies_only_use_captured_bytes() {
        let packages = captured();
        let cache = SchemaCache::new();
        let tool: ResourceLabel = "@workspace//read:tool".parse().unwrap();
        let revision =
            |package: &ResourcePackage| Some(Blake3Digest::of(package.to_string().as_bytes()));
        let input = |source| {
            packages.bind_schema(&cache, &tool, SchemaBoundary::Arguments, source, revision)
        };
        let file = "file.json".parse().unwrap();
        let missing = "undeclared.json".parse().unwrap();
        let declaration = "args.json".parse().unwrap();
        for source in [
            SchemaSource::Inline(br#"{"type":"object","additionalProperties":false}"#),
            SchemaSource::File(&file),
            reference(":options"),
        ] {
            let bound = input(source).unwrap();
            assert!(bound.validate(&json!({})).is_ok());
            assert_eq!(bound.revision(), revision(&tool.package).unwrap());
        }
        assert_eq!(cache.len(), 1);
        let result = packages
            .bind_schema(
                &cache,
                &tool,
                SchemaBoundary::Success,
                reference("@workspace//shared:result"),
                revision,
            )
            .unwrap();
        assert!(result.validate(&json!("excerpt")).is_ok());
        assert_eq!(result.label().to_string(), "@workspace//shared:result");
        assert_eq!(
            result.revision(),
            revision(&result.label().package).unwrap()
        );
        assert_ne!(result.revision(), revision(&tool.package).unwrap());
        assert!(matches!(
            input(SchemaSource::File(&missing)),
            Err(SchemaBindingError::MissingSource)
        ));
        // A schema export is addressable by label but does not become
        // a file binding unless the package explicitly lists the asset.
        assert!(matches!(
            input(SchemaSource::File(&declaration)),
            Err(SchemaBindingError::MissingSource)
        ));
        assert!(matches!(
            input(reference("//shared:result")),
            Err(SchemaBindingError::Invalid(_))
        ));
        assert!(matches!(
            packages.bind_schema(
                &cache,
                &tool,
                SchemaBoundary::Success,
                reference("//shared:result"),
                |_| None
            ),
            Err(SchemaBindingError::MissingRevision)
        ));
    }

    #[test]
    fn a_schema_reference_must_resolve_and_belong_to_the_dependency_graph() {
        let packages = captured();
        let cache = SchemaCache::new();
        let tool = "@workspace//read:tool".parse().unwrap();
        let bind = |target| {
            packages.bind_schema(
                &cache,
                &tool,
                SchemaBoundary::Success,
                reference(target),
                |_| Some(Blake3Digest::of(b"frozen")),
            )
        };
        for (label, expected) in [
            ("//shared:private", BindingError::Private),
            ("//shared:manual", BindingError::WrongKind),
            (":unknown", BindingError::Missing),
        ] {
            assert!(matches!(bind(label), Err(SchemaBindingError::Dependency(
                DependencyError::Binding(actual))) if actual == expected));
        }
        assert!(matches!(
            bind("//shared:other"),
            Err(SchemaBindingError::Dependency(DependencyError::Undeclared))
        ));
        assert!(matches!(
            packages.resolve_dependency(
                &"@workspace//read:missing".parse().unwrap(),
                ":options".parse().unwrap(),
                ResourceKind::Schema
            ),
            Err(DependencyError::Binding(BindingError::Missing))
        ));
        assert!(cache.is_empty());
    }
}
