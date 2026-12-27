//! The opt-in bundled reader, from the captured manifest to both views (#1594).

use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

use serde_json::json;
use verona_config::{packages::Candidates, resources::ResourceAlias};
use verona_core::{
    prepare::{
        packages::{FrozenPackages, PackageImplementation, PackagePlan},
        render::{CheckedTemplate, ViewFacts},
        schemas::SchemaSource,
        tools::ToolBinding,
    },
    scheduler::SchedulerConfig,
};
use verona_exec::{env::Environment, local::LocalEnvironment};
use verona_prompt::{
    registry::{ProfileTemplate, TemplateSource},
    template::{RenderProfile, TemplateId},
};
use verona_testkit::checkout::config_root;
use verona_tools::{
    context::{EnvironmentHandle, ToolContext, test_operation_id},
    meta::FileAccess,
    registry::{ToolOrigin, ToolRegistry},
    result::{EffectCertainty, ExecutionStatus, SourceCompleteness},
    tool::{FamilyDefault, NativeTool},
    validate::{SchemaBoundary, SchemaCache},
};
use verona_tools_fs::{read::ReadTool, state::FileStateTracker};
use verona_types::{
    Blake3Digest,
    resource::{ResourceKind, ResourceLabel},
};

pub(super) fn plan() -> PackagePlan {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../verona-tools-fs/resources")
        .canonicalize()
        .unwrap();
    PackagePlan {
        hosts: vec![(
            "builtin".parse().unwrap(),
            root.try_into().unwrap(),
            Candidates::Immediate,
        )],
        aliases: vec![(
            ResourceAlias {
                kind: ResourceKind::Tool,
                name: "read".parse().unwrap(),
            },
            "@builtin//read:tool".parse().unwrap(),
        )],
        ..PackagePlan::default()
    }
}

pub(super) fn implementation() -> (ResourceLabel, PackageImplementation) {
    (
        "@builtin//read:tool".parse().unwrap(),
        PackageImplementation::Builtin {
            build: Blake3Digest::of(b"bundled-reader-test"),
        },
    )
}

pub(super) fn views(
    frozen: &FrozenPackages,
    cache: &SchemaCache,
) -> BTreeMap<ResourceLabel, CheckedTemplate> {
    let (owner, _) = implementation();
    let revision = frozen.revision(&owner.package).unwrap();
    let contract = frozen
        .prepared()
        .bind_schema(
            cache,
            &owner,
            SchemaBoundary::Success,
            SchemaSource::Reference(":records".parse().unwrap()),
            |package| frozen.revision(package),
        )
        .unwrap();
    let mut views = BTreeMap::new();
    for name in ["plain", "xml"] {
        let label = owner.package.label(name.parse().unwrap());
        let bytes = frozen.prepared().inventory().source(&label).unwrap();
        let template = ProfileTemplate::register(
            RenderProfile::View,
            label.clone(),
            revision,
            TemplateSource {
                id: &TemplateId::new(format!("{name}.j2")).unwrap(),
                text: std::str::from_utf8(bytes).unwrap(),
            },
            &[],
        )
        .unwrap();
        views.insert(
            label,
            CheckedTemplate::bind(cache, template, &contract).unwrap(),
        );
    }
    views
}

pub(super) fn register(
    registry: &mut ToolRegistry,
    reader: Arc<ReadTool>,
    native: Arc<dyn NativeTool>,
    frozen: &FrozenPackages,
) -> BTreeMap<ResourceLabel, CheckedTemplate> {
    let cache = SchemaCache::new();
    let views = views(frozen, &cache);
    registry.register(ToolOrigin::Builtin, reader).unwrap();
    let original = registry.get("read").unwrap().definition().clone();
    let added = frozen
        .register_tool(
            &cache,
            registry,
            ToolBinding {
                alias: "read".parse().unwrap(),
                origin: ToolOrigin::Builtin,
                default: FamilyDefault::KeepBuiltin,
                views: &views,
            },
            native,
        )
        .unwrap();
    assert_eq!(registry.get("read").unwrap().definition(), &original);
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].as_str(), "read.matches");
    views
}

#[tokio::test]
async fn two_views_of_one_checked_result_leave_the_source_and_default_alone() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let env: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(&root).unwrap());
    let frozen = plan()
        .prepare(
            &SchedulerConfig::default(),
            &config_root(&root),
            env.roots(),
        )
        .unwrap()
        .freeze([implementation()])
        .unwrap();
    let mut registry = ToolRegistry::new();
    let tracker = Arc::new(FileStateTracker::new());
    let reader = Arc::new(ReadTool::new(Arc::clone(&tracker)));
    let views = register(&mut registry, Arc::clone(&reader), reader, &frozen);
    let named = registry.get("read.matches").unwrap();
    assert_eq!(named.builtin_files(), Some(FileAccess::Read));
    let mode = named.native_mode().unwrap();
    assert!(mode.deferred());
    assert_eq!(mode.view().unwrap().name.as_str(), "plain");
    let manual = frozen.manual(&mode.manual().unwrap().label).unwrap();
    assert_eq!(
        manual
            .select(Some(&"windows".parse().unwrap()))
            .unwrap()
            .len(),
        1
    );

    let path = "review&notes";
    let source = "first </window> ```\nother\nlast\n";
    fs::write(root.join(path), source).unwrap();
    let ctx = ToolContext::new(test_operation_id(1))
        .with_environment(EnvironmentHandle::new(Arc::clone(&env)));
    let result = registry
        .call(
            "read.matches",
            &ctx,
            json!({"path":path,"patterns":["first","last"]}),
        )
        .await;
    assert_eq!(
        result.observation().execution,
        Some((ExecutionStatus::Success, EffectCertainty::Known)),
        "{result:?}"
    );
    assert_eq!(
        result.observation().completeness,
        SourceCompleteness::Complete
    );
    let value = result.structured.unwrap();
    assert_eq!(value["windows"].as_array().unwrap().len(), 2);
    assert!(
        !tracker
            .get(&env.resolve(Path::new(path)).unwrap())
            .unwrap()
            .range
            .is_full()
    );
    let facts = ViewFacts {
        tool: mode.alias(),
        mode: mode.mode(),
        shown_windows: 1,
        omitted_windows: Some(1),
    };
    fs::write(root.join(path), "revised source").unwrap();
    for (label, view) in views {
        let text = view.render_view(value.clone(), facts).unwrap();
        assert!(text.contains("first </window> "), "{text}");
        assert!(text.contains("````\n"));
        assert!(!text.contains("last"));
        assert!(!text.contains("revised source"));
        if label.name.as_str() == "xml" {
            assert!(text.contains("review&amp;notes"));
            assert!(text.contains("<window lines=\"1-1\" hits=\"1\">"));
        } else {
            assert!(text.contains("Lines 1–1 (hits 1)"));
        }
    }
    let result = registry.call("read", &ctx, json!({"path":path})).await;
    assert_eq!(result.joined_text(), "1\trevised source");
    assert!(
        tracker
            .get(&env.resolve(Path::new(path)).unwrap())
            .unwrap()
            .range
            .is_full()
    );
}
