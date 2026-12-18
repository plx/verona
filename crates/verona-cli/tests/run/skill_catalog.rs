//! The recorded catalog, the frozen preamble and the transmitted skill listing agree.
use super::*;
use std::sync::Arc;
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_core::prepare::RequestPreamble;
use verona_model::{
    capability::Manual,
    epoch::Epoch,
    id::{ObjectRef, Seq},
    invocation::InvocationInput,
};
use verona_skills::{
    skill::SkillName,
    snapshot::{Inclusion, Snapshot},
};
use verona_store::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    objects::{Digest, ObjectStore},
};

fn object<T: serde::de::DeserializeOwned>(store: &ProjectStore, reference: ObjectRef) -> T {
    let raw = store
        .objects()
        .get(&Digest::from_bytes(*reference.digest()))
        .expect("stored immutable object");
    serde_json::from_slice(&raw.bytes).expect("expected object format")
}

struct Evidence {
    catalog_ref: ObjectRef,
    catalog: Snapshot,
    preamble: RequestPreamble,
    request: Value,
}

fn evidence(store: &ProjectStore, session: SessionId) -> Evidence {
    let events = store
        .read_events(&session, Seq::ZERO)
        .expect("session events");
    let data = |kind| {
        events
            .iter()
            .find(|e| e.kind.as_str() == kind)
            .expect("recorded fact")
            .data
            .clone()
    };
    let epoch: Epoch = serde_json::from_value(data("epoch.started")).expect("epoch payload");
    let input: InvocationInput =
        serde_json::from_value(data("invocation.prepared")).expect("invocation payload");
    assert_eq!(input.preamble_ref, epoch.preamble_ref);
    let preamble: RequestPreamble = object(store, epoch.preamble_ref);
    let catalog_ref = preamble.skill_catalog_ref().expect("recorded catalog");
    Evidence {
        catalog_ref,
        catalog: object(store, catalog_ref),
        preamble,
        request: object(store, input.request_ref),
    }
}

fn install_sources(f: &Fixture) -> PathBuf {
    let dir = f.root.join(".verona/skills/guide");
    let shadowed = f.root.join("home/config/skills/guide");
    let disabled = f.root.join(".claude/skills/hidden");
    for path in [&dir, &shadowed, &disabled] {
        std::fs::create_dir_all(path).expect("create fixture package");
    }
    std::fs::write(
        shadowed.join("SKILL.md"),
        "---\nname: guide\ndescription: The personal guide.\n---\nPersonal private body.",
    )
    .expect("install personal guide");
    std::fs::write(
        disabled.join("SKILL.md"),
        "---\nname: hidden\ndescription: Disabled skill.\n---\nDisabled body.",
    )
    .expect("install disabled guide");
    dir
}

fn assert_portable(store: &ProjectStore, session: SessionId, destination: &ProjectStore) {
    let mut bundle = Vec::new();
    store
        .export_session(session, &mut bundle)
        .expect("export catalog");
    destination
        .import_session(&bundle[..])
        .expect("restore catalog");
    let original = evidence(store, session);
    let restored = evidence(destination, session);
    assert_eq!(restored.catalog, original.catalog);
    for source in restored.catalog.available {
        assert_eq!(
            object::<Manual>(destination, source.manual_ref),
            object::<Manual>(store, source.manual_ref)
        );
    }
}

#[tokio::test]
async fn installed_skills_are_snapshotted_while_only_selected_metadata_reaches_the_provider() {
    let f = Fixture::new();
    let dir = install_sources(&f);
    let manifest = dir.join("SKILL.md");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&server)
        .await;
    let mut sessions: Vec<SessionId> = Vec::new();
    for version in ["original", "changed"] {
        std::fs::write(
            &manifest,
            format!(
                "---\nname: guide\ndescription: {version} guide.\n---\nPrivate body {version}."
            ),
        )
        .unwrap();
        let result = f
            .command(&server.uri())
            .args([
                "-c",
                "instructions.sources.claude=false",
                "-o",
                "json",
                "Review.",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result: Value = serde_json::from_slice(&result.stdout).unwrap();
        sessions.push(result["session"].as_str().unwrap().parse().unwrap());
    }
    std::fs::remove_file(&manifest).unwrap();
    let resumed = f
        .subcommand(&server.uri(), "sessions")
        .args([
            "resume",
            &sessions[0].to_string(),
            "--prompt",
            "Continue.",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let layout = StorageLayout::under_home(f.root.join("home"));
    let data = layout
        .project_data(&ProjectIdentity::resolve(&f.root).unwrap())
        .unwrap();
    let store = ProjectStore::open(data.dir(), Arc::new(ModelIndexer)).unwrap();
    let imported = ProjectStore::open(f.root.join("imported"), Arc::new(ModelIndexer)).unwrap();
    assert_portable(&store, sessions[0], &imported);
    let sent = server.received_requests().await.unwrap();
    let first: Value = sent[0].body_json().unwrap();
    let resumed: Value = sent[2].body_json().unwrap();
    assert_eq!(first["system"], resumed["system"]);
    let mut refs = Vec::new();
    for ((session, received), version) in
        sessions.into_iter().zip(sent).zip(["original", "changed"])
    {
        let e = evidence(&store, session);
        assert_eq!(e.catalog.available.len(), 2);
        let guide = SkillName::new("guide").unwrap();
        let source = e.catalog.listed(&guide).unwrap();
        assert_eq!(source.path, dir.canonicalize().unwrap().join("SKILL.md"));
        assert_eq!(e.catalog.available[1].inclusion, Inclusion::Shadowed);
        assert_eq!(
            source.manual_ref,
            e.preamble
                .capability_index()
                .get("guide")
                .unwrap()
                .reference
        );
        let manual: Manual = object(&store, source.manual_ref);
        assert!(manual.body.contains(&format!("Private body {version}.")));
        let received: Value = received.body_json().unwrap();
        assert_eq!(e.request["system"], received["system"]);
        let metadata = e.request["system"].to_string();
        assert!(metadata.contains(&format!("guide: {version} guide.")));
        assert!(!metadata.contains("Private body"));
        assert!(!metadata.contains("personal guide"));
        assert!(!metadata.contains("Disabled skill"));
        refs.push(e.catalog_ref);
    }
    assert_ne!(refs[0], refs[1]);
}
