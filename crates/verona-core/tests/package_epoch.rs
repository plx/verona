//! Immutable host dependencies of the generating request (#1580).

#![cfg(test)]
#![cfg(unix)]

use std::{fs, path::Path, sync::Arc, time::Duration};
use verona_config::{packages::Candidates, resources::ResourceAlias};
use verona_content::item::{Item, Role};
use verona_core::{
    r#loop::{AgentLoop, LoopConfig, LoopSetup, LoopStop},
    prepare::{
        ModelConfig, RequestPreamble,
        packages::{
            DependencyError, FreezeError, FrozenPackages, GraphError, PackageImplementation,
            PackagePlan, PreparedPackages, RegistrationError,
        },
    },
    scheduler::SchedulerConfig,
    session::{Session, SessionEnv},
};
use verona_exec::env::Roots;
use verona_provider::adapter::Credentials;
use verona_store::{
    journal::SqliteJournal,
    objects::{FsObjectStore, MemoryObjectStore, ObjectError, ObjectStore},
};
use verona_testkit::{
    checkout::config_root,
    scripted::{Matcher, Script, ScriptedProvider, Turn},
};
use verona_tools::registry::ToolRegistry;
use verona_types::{
    Blake3Digest,
    resource::{ResourceKind, ResourceLabel},
};

const DECLARATION: &str = r#"version: 1
assets: [bin/helper, bin/other]
resources:
  tool:
    kind: tool
    public: true
    source: tool.yaml
    dependencies:
      - {label: ":input", kind: schema}
      - {label: "//library:manual", kind: manual}
  input: {kind: schema, source: private.json}
"#;

fn label() -> ResourceLabel {
    "@acme//transform:tool".parse().unwrap()
}

fn alias() -> ResourceAlias {
    ResourceAlias {
        name: "format".parse().unwrap(),
        kind: ResourceKind::Tool,
    }
}

fn implementation() -> PackageImplementation {
    PackageImplementation::Executable {
        file: "bin/helper".parse().unwrap(),
        arguments: vec!["--stdin".to_owned()],
        platform: "macos".parse().unwrap(),
        architecture: "aarch64".parse().unwrap(),
        runtime: Blake3Digest::of(b"runtime-v1"),
    }
}

fn install(root: &Path) {
    let package = root.join("transform");
    fs::create_dir_all(package.join("bin")).unwrap();
    fs::create_dir(root.join("library")).unwrap();
    for (name, text) in [
        ("package.yaml", DECLARATION),
        ("tool.yaml", "name: format"),
        ("private.json", "{}"),
        ("bin/helper", "original-helper"),
        ("bin/other", "second-helper"),
    ] {
        fs::write(package.join(name), text).unwrap();
    }
    fs::write(
        root.join("library/MANUAL.md"),
        "private text outside the request",
    )
    .unwrap();
}

fn plan(root: &Path) -> PackagePlan {
    PackagePlan {
        hosts: vec![(
            "acme".parse().unwrap(),
            root.to_owned().try_into().unwrap(),
            Candidates::Immediate,
        )],
        aliases: vec![(alias(), label())],
        protected: vec![ResourceAlias {
            name: "read".parse().unwrap(),
            kind: ResourceKind::Tool,
        }],
        ..PackagePlan::default()
    }
}

fn roots(root: &Path) -> Roots {
    Roots::new(root).unwrap()
}

fn register(root: &Path) -> Result<PreparedPackages, RegistrationError> {
    plan(root).prepare(
        &SchedulerConfig::default(),
        &config_root(root),
        &roots(root),
    )
}

fn freeze(root: &Path) -> FrozenPackages {
    register(root)
        .unwrap()
        .freeze([(label(), implementation())])
        .unwrap()
}

fn revision(packages: &FrozenPackages) -> Blake3Digest {
    packages.revision(&label().package).unwrap()
}

#[test]
fn relocation_is_stable_and_every_private_or_external_dependency_counts() {
    let original = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let root = other.path();
    install(original.path());
    install(root);
    let baseline = revision(&freeze(original.path()));
    assert_eq!(baseline, revision(&freeze(root)));
    for path in [
        "transform/private.json",
        "transform/bin/helper",
        "library/MANUAL.md",
    ] {
        let source = root.join(path);
        let bytes = fs::read(&source).unwrap();
        fs::write(&source, "replacement").unwrap();
        assert_ne!(baseline, revision(&freeze(root)), "{path}");
        fs::write(source, bytes).unwrap();
    }
    assert_eq!(baseline, revision(&freeze(root)));
    let prepared = register(root).unwrap();
    for field in ["executable", "runtime", "platform", "arguments"] {
        let mut changed = implementation();
        if let PackageImplementation::Executable {
            file,
            arguments,
            platform,
            runtime,
            ..
        } = &mut changed
        {
            match field {
                "executable" => *file = "bin/other".parse().unwrap(),
                "runtime" => *runtime = Blake3Digest::of(b"runtime-v2"),
                "platform" => *platform = "linux".parse().unwrap(),
                _ => arguments.push("extra".to_owned()),
            }
        }
        assert_ne!(
            baseline,
            revision(&prepared.freeze([(label(), changed)]).unwrap()),
            "{field}"
        );
    }
    assert!(matches!(
        prepared.freeze([(label(), implementation()), (label(), implementation())]),
        Err(FreezeError::Implementation)
    ));
    for path in ["bin/missing", "private.json", "package.yaml"] {
        let mut missing = implementation();
        if let PackageImplementation::Executable { file, .. } = &mut missing {
            *file = path.parse().unwrap();
        }
        assert!(matches!(
            prepared.freeze([(label(), missing)]),
            Err(FreezeError::Implementation)
        ));
    }
}

#[test]
fn only_captured_owners_and_revision_dependencies_can_bind() {
    let temp = tempfile::tempdir().unwrap();
    install(temp.path());
    let prepared = register(temp.path()).unwrap();
    let target = || "//library:manual".parse().unwrap();
    let local = prepared
        .resolve_dependency(&label(), ":input".parse().unwrap(), ResourceKind::Schema)
        .unwrap();
    let external = prepared
        .resolve_dependency(&label(), target(), ResourceKind::Manual)
        .unwrap();
    assert_eq!(external.to_string(), "@acme//library:manual");
    assert!(matches!(
        prepared.resolve_dependency(&local, target(), ResourceKind::Manual),
        Err(DependencyError::Undeclared)
    ));
    assert!(matches!(
        prepared.resolve_dependency(
            &"@acme//transform:missing".parse().unwrap(),
            ":input".parse().unwrap(),
            ResourceKind::Schema
        ),
        Err(DependencyError::Binding(_))
    ));
}

#[test]
fn registration_rejects_a_local_cycle_and_a_cycle_through_an_export() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install(root);
    let source = root.join("transform/package.yaml");
    fs::write(
        &source,
        DECLARATION.replace(":input\", kind: schema", ":tool\", kind: tool"),
    )
    .unwrap();
    assert!(matches!(
        register(root),
        Err(RegistrationError::Graph(GraphError::Cycle(_)))
    ));
    fs::write(&source, DECLARATION).unwrap();
    fs::write(
        root.join("library/package.yaml"),
        r#"version: 1
resources:
  manual:
    kind: manual
    source: MANUAL.md
    public: true
    dependencies: [{label: "//transform:tool", kind: tool}]
"#,
    )
    .unwrap();
    let error = register(root).unwrap_err();
    assert!(matches!(
        error,
        RegistrationError::Graph(GraphError::Cycle(_))
    ));
    fs::write(
        &source,
        DECLARATION.replace("//library:manual", "//library:unknown"),
    )
    .unwrap();
    let error = register(root).unwrap_err();
    assert!(matches!(
        error,
        RegistrationError::Graph(GraphError::Reference { .. })
    ));
    assert!(error.to_string().len() < 256);
}

#[tokio::test(start_paused = true)]
async fn the_generating_invocation_keeps_its_files_through_refresh_and_replay() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("packages");
    install(&root);
    let store = Arc::new(FsObjectStore::open(temp.path().join("objects")).unwrap());
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::<FsObjectStore>::clone(&store),
    );
    let mut prepared = register(&root).unwrap();
    let first = prepared.freeze([(label(), implementation())]).unwrap();
    let mut preamble = RequestPreamble::default();
    let index = preamble.pin_packages(store.as_ref(), &first).unwrap();
    assert_eq!(preamble.package_index_ref(), Some(index));
    assert!(matches!(
        preamble.pin_packages(store.as_ref(), &first),
        Err(FreezeError::AlreadyPinned)
    ));
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&started);
    let turn = Turn::new()
        .expect(Matcher::new("start refresh", move |_| {
            signal.notify_one();
            true
        }))
        .delay(Duration::from_secs(1))
        .text("done");
    let provider = Arc::new(ScriptedProvider::new(Script::new().turn(turn)));
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&provider),
        credentials: Credentials::None,
        preamble,
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    };
    let mut agent = AgentLoop::start(Session::create(env.clone()).unwrap(), setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Format the text."))
        .unwrap();
    let refresh = async {
        started.notified().await;
        fs::write(root.join("transform/bin/helper"), "replacement").unwrap();
        prepared
            .refresh(
                &plan(&root),
                &SchedulerConfig::default(),
                &config_root(&root),
                &roots(&root),
            )
            .unwrap();
        let second = prepared.freeze([(label(), implementation())]).unwrap();
        assert_ne!(revision(&first), revision(&second));
        fs::remove_dir_all(&root).unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(agent.run(), refresh)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap().stop, LoopStop::EndTurn);
    provider.assert_finished();
    let id = agent.session().id();
    let before = agent
        .session()
        .state()
        .invocations
        .records()
        .next()
        .unwrap()
        .input
        .clone();
    let sent = store.get(before.request_ref.as_digest()).unwrap().bytes;
    assert!(!String::from_utf8_lossy(&sent).contains("private text"));
    drop(agent);
    let reopened = Session::open(env, id).unwrap();
    let input = &reopened.state().invocations.records().next().unwrap().input;
    assert_eq!(&before, input);
    assert_eq!(
        store.get(input.request_ref.as_digest()).unwrap().bytes,
        sent
    );
    let recovered = FrozenPackages::for_invocation(reopened.store(), input)
        .unwrap()
        .unwrap();
    assert_eq!(revision(&first), revision(&recovered));
    assert_eq!(
        recovered.prepared().bindings().lookup(&alias()),
        Ok(&label())
    );
    assert_eq!(recovered.dependencies(&label()).unwrap().len(), 2);
    assert_eq!(recovered.implementation(&label()), Some(&implementation()));
    let package = &recovered.prepared().inventory().packages()[&label().package];
    assert_eq!(package.files()["bin/helper"].as_ref(), b"original-helper");
    fs::remove_file(store.object_path(&Blake3Digest::of(b"original-helper"))).unwrap();
    assert!(matches!(
        FrozenPackages::for_invocation(reopened.store(), input),
        Err(FreezeError::Store(ObjectError::NotFound { .. }))
    ));
}

#[test]
fn old_preambles_keep_their_original_bytes_without_a_package_index() {
    let old = br#"{"system":[{"source":"system:0","text":"older epoch"}]}"#;
    let preamble: RequestPreamble = serde_json::from_slice(old).unwrap();
    assert!(
        preamble
            .load_packages(&MemoryObjectStore::new())
            .unwrap()
            .is_none()
    );
    assert_eq!(preamble.to_bytes().unwrap().as_slice(), old);
}

#[test]
fn a_portable_bundle_follows_declared_files_but_no_links_inside_their_contents() {
    use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
    use verona_types::MediaType;
    let temp = tempfile::tempdir().unwrap();
    let db =
        |dir| Arc::new(ProjectStore::open(temp.path().join(dir), Arc::new(ModelIndexer)).unwrap());
    let source = db("data");
    let unrelated = source
        .objects()
        .put(&MediaType::OCTET_STREAM, b"not part of the session")
        .unwrap()
        .meta
        .object_ref();
    let root = temp.path().join("packages");
    install(&root);
    let text = serde_json::to_vec(&serde_json::json!({"package_index_ref": unrelated})).unwrap();
    fs::write(root.join("transform/private.json"), &text).unwrap();
    let packages = freeze(&root);
    let mut session = Session::create(SessionEnv::for_project(&source)).unwrap();
    let mut preamble = RequestPreamble::default();
    preamble.pin_packages(session.store(), &packages).unwrap();
    session.start_epoch(&preamble).unwrap();
    let id = session.id();
    drop(session);
    let mut bundle = Vec::new();
    source.export_session(id, &mut bundle).unwrap();
    drop(source);
    fs::remove_dir_all(root).unwrap();
    let target = db("restored");
    target.import_session(&bundle[..]).unwrap();
    let restored = Session::open(SessionEnv::for_project(&target), id).unwrap();
    let epoch = restored.epoch().unwrap();
    let stored = restored
        .store()
        .get(epoch.preamble_ref.as_digest())
        .unwrap();
    let old: RequestPreamble = serde_json::from_slice(&stored.bytes).unwrap();
    let recovered = old.load_packages(restored.store()).unwrap().unwrap();
    assert_eq!(revision(&recovered), revision(&packages));
    assert_eq!(
        recovered.prepared().inventory().packages()[&label().package].files()["private.json"]
            .as_ref(),
        text
    );
    assert!(matches!(
        restored.store().get(unrelated.as_digest()),
        Err(ObjectError::NotFound { .. })
    ));
}
