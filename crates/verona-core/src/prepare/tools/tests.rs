//! Frozen static families at the registry boundary (#1588).

#![cfg(unix)]

mod modes;

pub(crate) use modes::bind;

use std::fs;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Barrier;
use verona_config::packages::Candidates;
use verona_exec::env::Roots;
use verona_prompt::{
    registry::{ProfileTemplate, TemplateSource},
    template::TemplateId,
};
use verona_tools::context::{ToolContext, test_operation_id};
use verona_tools::meta::ToolMeta;
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::source::SourceTrust;
use verona_tools::tool::NativeMode;
use verona_types::Blake3Digest;

use super::*;
use crate::prepare::packages::{PackagePlan, PreparedPackages};
use crate::scheduler::SchedulerConfig;

pub(crate) const TOOL: &str = r#"name: read
description: Read a file. Find matching lines with read.matches.
input_schemas:
  default: args.json
  matches: {type: object, properties: {path: {type: string}, before: {type: integer}}, required: [path], additionalProperties: false}
output_schemas:
  default: {type: string}
  windows: ":records"
modes:
  default: {input: default, output: default}
  matches: {input: matches, output: windows, view: ":plain", exposure: deferred}
  ranges: {input: matches, output: windows, exposure: deferred}
"#;
const VIEW: &str = "{{ result }}";
const ARGS: &str = r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}"#;
const OUTPUT: &str = r#"{"type":"array","items":{"type":"string"}}"#;

fn alias() -> ResourceName {
    "read".parse().unwrap()
}

fn label() -> ResourceLabel {
    "@builtin//read:tool".parse().unwrap()
}

fn prepare(declaration: &str) -> PreparedPackages {
    prepare_with(declaration, OUTPUT, VIEW)
}

fn prepare_with(declaration: &str, output: &str, view: &str) -> PreparedPackages {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let package = root.join("read");
    fs::create_dir(&package).unwrap();
    fs::write(
        package.join("package.yaml"),
        r"version: 1
assets: [args.json]
resources:
  tool: {kind: tool, public: true, source: tool.yaml}
  records: {kind: schema, source: output.json}
  plain: {kind: view, source: plain.md}
  manual: {kind: manual, source: MANUAL.md}
",
    )
    .unwrap();
    for (file, text) in [
        ("tool.yaml", declaration),
        ("args.json", ARGS),
        ("undeclared.json", ARGS),
        ("MANUAL.md", "This manual is literal."),
        ("output.json", output),
        ("plain.md", view),
    ] {
        fs::write(package.join(file), text).unwrap();
    }
    let alias = ResourceAlias {
        kind: ResourceKind::Tool,
        name: alias(),
    };
    let plan = PackagePlan {
        hosts: vec![(
            "builtin".parse().unwrap(),
            root.clone().try_into().unwrap(),
            Candidates::Immediate,
        )],
        aliases: vec![(alias, label())],
        ..PackagePlan::default()
    };
    // The source tree is gone by the time we register and dispatch.
    plan.prepare(
        &SchedulerConfig::default(),
        &verona_testkit::checkout::config_root(&root),
        &Roots::new(&root).unwrap(),
    )
    .unwrap()
}

fn implementation(build: &[u8]) -> PackageImplementation {
    PackageImplementation::Builtin {
        build: Blake3Digest::of(build),
    }
}

pub(crate) fn frozen(declaration: &str) -> FrozenPackages {
    frozen_with(declaration, OUTPUT, VIEW)
}

pub(crate) fn frozen_with(declaration: &str, output: &str, view: &str) -> FrozenPackages {
    prepare_with(declaration, output, view)
        .freeze([(label(), implementation(b"v1"))])
        .unwrap()
}

pub(crate) fn views(
    frozen: &FrozenPackages,
    input: &str,
) -> BTreeMap<ResourceLabel, CheckedTemplate> {
    views_with(frozen, input, OUTPUT, VIEW)
}

pub(crate) fn views_with(
    frozen: &FrozenPackages,
    input: &str,
    output: &str,
    view: &str,
) -> BTreeMap<ResourceLabel, CheckedTemplate> {
    let label: ResourceLabel = "@builtin//read:plain".parse().unwrap();
    let revision = frozen.revision(&label.package).unwrap();
    let cache = SchemaCache::new();
    let contract = cache
        .native(
            &input.parse().unwrap(),
            revision,
            SchemaBoundary::Success,
            output.as_bytes(),
        )
        .unwrap();
    let template = ProfileTemplate::register(
        RenderProfile::View,
        label.clone(),
        revision,
        TemplateSource {
            id: &TemplateId::new("plain.md").unwrap(),
            text: view,
        },
        &[],
    )
    .unwrap();
    BTreeMap::from([(
        label,
        CheckedTemplate::bind(&cache, template, &contract).unwrap(),
    )])
}

struct Echo(Barrier);

#[async_trait]
impl NativeTool for Echo {
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(
        &self,
        mode: &NativeMode,
        _: &ToolContext,
        _: Value,
    ) -> Result<ToolResult, ToolError> {
        self.0.wait().await;
        let value = if mode.is_default() {
            json!("default")
        } else {
            json!([mode.mode()])
        };
        Ok(ToolResult::new(vec![]).with_structured(value))
    }
}

fn register(
    frozen: &FrozenPackages,
    registry: &mut ToolRegistry,
    origin: ToolOrigin,
    view_schema: &str,
) -> Result<Vec<ToolName>, ToolBindingError> {
    frozen.register_tool(
        &SchemaCache::new(),
        registry,
        ToolBinding {
            alias: alias(),
            origin,
            default: FamilyDefault::Register,
            views: &views(frozen, view_schema),
        },
        Arc::new(Echo(Barrier::new(2))),
    )
}

pub(crate) const RECORDS: &str = "@builtin//read:records";

#[tokio::test]
async fn concurrent_calls_use_their_named_modes_even_when_both_accept_the_input() {
    let frozen = frozen(TOOL);
    let mut registry = ToolRegistry::new();
    register(&frozen, &mut registry, ToolOrigin::Builtin, RECORDS).unwrap();
    assert_eq!(
        registry.names().collect::<Vec<_>>(),
        ["read", "read.matches", "read.ranges"]
    );
    assert!(!registry.contains("read.default"));
    let mode = |name| registry.get(name).unwrap().native_mode().unwrap();
    assert_eq!(mode("read").mode().as_str(), "default");
    assert!(!mode("read").deferred());
    assert!(mode("read.matches").deferred());
    assert_eq!(
        mode("read.matches").success().label(),
        mode("read.ranges").success().label()
    );
    assert_eq!(mode("read.matches").view().unwrap().name.as_str(), "plain");
    assert!(mode("read.ranges").view().is_none());
    assert!(mode("read.matches").manual().is_none());
    let args = json!({"path":"file.txt"});
    let first = ToolContext::new(test_operation_id(1));
    let second = ToolContext::new(test_operation_id(2));
    let (bare, named) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            registry.try_call("read", &first, args.clone()),
            registry.try_call("read.matches", &second, args),
        )
    })
    .await
    .unwrap();
    assert_eq!(bare.unwrap().structured, Some(json!("default")));
    assert_eq!(named.unwrap().structured, Some(json!(["matches"])));
}

#[test]
fn malformed_families_never_publish_partial_tools() {
    for bad in [
        TOOL.replace("  default: args.json\n", ""),
        TOOL.replace("  default: {type: string}\n", ""),
        TOOL.replace("  default: {input: default, output: default}\n", ""),
        TOOL.replace("input: default", "input: matches"),
        TOOL.replace("output: default", "output: windows"),
        TOOL.replace("  ranges:", "  matches:"),
        TOOL.replace("  ranges:", "  read.default:"),
        TOOL.replace("input: matches", "input: absent"),
        TOOL.replace("output: windows", "output: absent"),
        TOOL.replace(":records", ":missing"),
        TOOL.replace(":records", ":plain"),
        TOOL.replace(":plain", ":missing"),
        TOOL.replace("view: \":plain\"", "manual: \":plain\""),
        TOOL.replace("args.json", "missing.json"),
        TOOL.replace("args.json", "undeclared.json"),
    ] {
        assert_ne!(bad, TOOL);
        let mut registry = ToolRegistry::new();
        assert!(
            register(&frozen(&bad), &mut registry, ToolOrigin::Builtin, RECORDS).is_err(),
            "{bad}"
        );
        assert!(registry.is_empty());
    }
}

#[test]
fn launch_and_view_must_belong_to_this_capture() {
    let prepared = prepare(TOOL);
    assert!(
        prepared
            .freeze([
                (label(), implementation(b"a")),
                (label(), implementation(b"b"))
            ])
            .is_err()
    );
    let mut registry = ToolRegistry::new();
    let unbound = prepared.freeze([]).unwrap();
    assert!(register(&unbound, &mut registry, ToolOrigin::Builtin, RECORDS).is_err());
    let frozen = prepared.freeze([(label(), implementation(b"a"))]).unwrap();
    // The same bytes at a different schema identity cannot bind a view.
    assert!(
        register(
            &frozen,
            &mut registry,
            ToolOrigin::Builtin,
            "@builtin//read:other"
        )
        .is_err()
    );
    assert!(registry.is_empty());
}

#[test]
fn extension_origin_always_gets_conservative_metadata() {
    let mut registry = ToolRegistry::new();
    let frozen = frozen(TOOL);
    let server = ToolOrigin::mcp("notes".parse().unwrap());
    assert!(register(&frozen, &mut registry, server, RECORDS).is_err());
    let origin = ToolOrigin::extension("notes".parse().unwrap());
    register(&frozen, &mut registry, origin.clone(), RECORDS).unwrap();
    for tool in registry.iter() {
        assert_eq!(tool.trust(), SourceTrust::Untrusted);
        assert_eq!(tool.meta(), &ToolMeta::conservative());
        assert_eq!(tool.origin(), &origin);
        assert_eq!(
            tool.native_mode().unwrap().qualified().as_str(),
            tool.name()
        );
    }
    assert!(registry.contains("notes__read.matches"));
    assert!(!registry.contains("read"));
    let previous = registry.definitions();
    assert!(register(&frozen, &mut registry, origin, RECORDS).is_err());
    assert_eq!(registry.definitions(), previous);
}

#[test]
fn a_manual_is_optional_and_never_a_tool_grant() {
    let tool = TOOL.replace("name: read", "name: read\nmanual: \":manual\"");
    let mut registry = ToolRegistry::new();
    register(&frozen(&tool), &mut registry, ToolOrigin::Builtin, RECORDS).unwrap();
    assert_eq!(registry.len(), 3);
    let mode = registry.get("read.matches").unwrap().native_mode().unwrap();
    assert_eq!(
        mode.manual().unwrap().label,
        "@builtin//read:manual".parse().unwrap()
    );
    assert!(mode.manual().unwrap().section.is_none());
}

pub(crate) fn install_read_modes(
    registry: &mut ToolRegistry,
    frozen: &FrozenPackages,
) -> Result<Vec<ToolName>, ToolBindingError> {
    frozen.register_tool(
        &SchemaCache::new(),
        registry,
        ToolBinding {
            alias: alias(),
            origin: ToolOrigin::Builtin,
            default: FamilyDefault::KeepBuiltin,
            views: &views(frozen, RECORDS),
        },
        Arc::new(Echo(Barrier::new(2))),
    )
}

#[test]
fn the_default_reader_keeps_its_surface_and_named_modes_inherit_file_policy() {
    use verona_tools::meta::FileAccess;
    use verona_tools::tool::Tool;
    use verona_tools_fs::{read::ReadTool, state::FileStateTracker};

    let mut registry = ToolRegistry::new();
    let reader = Arc::new(ReadTool::new(Arc::new(FileStateTracker::new())));
    let input = reader.input_schema();
    registry.register(ToolOrigin::Builtin, reader).unwrap();
    let old = registry.definitions();
    assert!(install_read_modes(&mut registry, &frozen(TOOL)).is_err());
    assert_eq!(registry.definitions(), old);
    let compatible = TOOL.replace("args.json", &input.to_string());
    let added = install_read_modes(&mut registry, &frozen(&compatible)).unwrap();
    let bare = registry.get("read").unwrap();
    assert_eq!(bare.definition(), &old[0]);
    assert!(bare.native_mode().is_none());
    assert_eq!(added.len(), 2);
    for name in &added {
        let advanced = registry.get(name.as_str()).unwrap();
        assert!(advanced.native_mode().is_some());
        assert_eq!(advanced.builtin_files(), Some(FileAccess::Read));
        assert_eq!(advanced.meta(), bare.meta());
        assert_eq!(
            advanced.tool().missing_path_text("below", "shown"),
            bare.tool().missing_path_text("below", "shown")
        );
    }
    let disjoint = compatible
        .replace("  matches:", "  other:")
        .replace("input: matches", "input: other")
        .replace("  ranges:", "  another:");
    let before = registry.definitions();
    assert!(install_read_modes(&mut registry, &frozen(&disjoint)).is_err());
    assert_eq!(registry.definitions(), before);
}

#[test]
fn an_unchanged_input_does_not_authorize_a_replacement_implementation() {
    use crate::prepare::RequestPreamble;
    use verona_prompt::system::SystemPrompt;
    use verona_store::objects::MemoryObjectStore;
    use verona_tools::schema::SchemaSubset;

    let prepared = prepare(TOOL);
    let original = prepared.freeze([(label(), implementation(b"v1"))]).unwrap();
    let replacement = prepared.freeze([(label(), implementation(b"v2"))]).unwrap();
    let bind = |capture: &FrozenPackages| {
        let mut registry = ToolRegistry::new();
        register(capture, &mut registry, ToolOrigin::Builtin, RECORDS).unwrap();
        registry
    };
    let first = bind(&original);
    let second = bind(&replacement);
    let name = "read.matches";
    let mode = first.get(name).unwrap().native_mode().unwrap();
    let current = second.get(name).unwrap().native_mode().unwrap();
    assert_eq!(mode.input().canonical(), current.input().canonical());
    assert_ne!(mode.identity(), current.identity());
    let store = MemoryObjectStore::new();
    let subset = SchemaSubset::full("fixture");
    let prompt = SystemPrompt { blocks: vec![] };
    let normal = RequestPreamble::assemble(&prompt, &first);
    assert!(normal.deferred_tools().get(name).is_some());
    assert!(normal.deferred_tools().get("read").is_none());
    let mut preamble = RequestPreamble::assemble_with_deferred(&prompt, &first, |_| false);
    assert!(preamble.deferred_tools().get(name).is_some());
    assert!(preamble.clone().with_native_mode(mode, &subset).is_err());
    preamble.pin_packages(&store, &original).unwrap();
    assert!(preamble.clone().with_native_mode(current, &subset).is_err());
    let saved = preamble.with_native_mode(mode, &subset).unwrap();
    let restored: RequestPreamble = serde_json::from_slice(&saved.to_bytes().unwrap()).unwrap();
    let cache = SchemaCache::new();
    let check = |mode: Option<&NativeMode>| {
        restored.native_contract(name, current.input().canonical(), mode, &cache)
    };
    assert!(check(Some(mode)).is_ok());
    assert!(check(Some(current)).is_err());
    assert!(check(None).is_err());
    assert_eq!(restored.package_index_ref(), Some(mode.package_index_ref()));
    assert_ne!(
        restored.package_index_ref(),
        Some(current.package_index_ref())
    );
}

#[tokio::test]
async fn static_modes_keep_mcp_order_and_cannot_be_reexported_as_legacy_tools() {
    use verona_script::stubs::ToolStubs;
    use verona_tools::source::ToolSource;
    use verona_tools_fs::{read::ReadTool, state::FileStateTracker};

    let mut registry = ToolRegistry::new();
    let server = ToolOrigin::mcp("reader".parse().unwrap());
    registry
        .register(
            server.clone(),
            Arc::new(ReadTool::new(Arc::new(FileStateTracker::new()))),
        )
        .unwrap();
    let old = registry.definitions();
    let original_stubs = ToolStubs::from_registry(&registry).unwrap();
    let frozen = frozen(TOOL);
    let extension = ToolOrigin::extension("ext".parse().unwrap());
    register(&frozen, &mut registry, extension, RECORDS).unwrap();
    register(&frozen, &mut registry, ToolOrigin::Builtin, RECORDS).unwrap();
    assert_eq!(
        registry.names().collect::<Vec<_>>(),
        [
            "read",
            "read.matches",
            "read.ranges",
            "ext__read",
            "ext__read.matches",
            "ext__read.ranges",
            "mcp__reader__read",
        ]
    );
    let mcp = registry.get("mcp__reader__read").unwrap();
    assert_eq!(mcp.origin(), &server);
    assert_eq!(mcp.definition(), &old[0]);
    assert!(mcp.native_mode().is_none());
    assert_eq!(ToolSource::list(&registry).await.unwrap(), old);
    let stubs = ToolStubs::from_registry(&registry).unwrap();
    assert_eq!(stubs.fingerprint(), original_stubs.fingerprint());
    assert_eq!(stubs.declarations(), original_stubs.declarations());
    assert_eq!(stubs.origins().collect::<Vec<_>>(), [&server]);
    let context = ToolContext::new(test_operation_id(1));
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            ToolSource::call(&registry, "read", &context, json!({"path":"file"}))
        )
        .await
        .unwrap()
        .is_err()
    );
}
