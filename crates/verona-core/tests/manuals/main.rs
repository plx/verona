//! Static guidance and the literal Agent Skills adapter (#1585).

#![cfg(test)]
#![cfg(unix)]

use std::{fs, path::Path};
use verona_config::{packages::Candidates, resources::ResourceAlias};
use verona_content::item::{Item, Role};
use verona_core::{
    capabilities::{decode_document, store_fragments},
    prepare::{
        RequestPreamble,
        packages::{FrozenPackages, PackagePlan},
    },
    scheduler::SchedulerConfig,
};
use verona_exec::env::Roots;
use verona_model::{
    entry::CapabilityAction,
    id::{IdGen, ObjectRef, SequentialIdGen},
};
use verona_skills::{
    discover::{Root, discover},
    skill::SkillName,
    snapshot::{Inclusion, Snapshot},
};
use verona_store::objects::{MemoryObjectStore, ObjectStore};
use verona_testkit::checkout::config_root;
use verona_types::resource::{ResourceKind, ResourceLabel};

const PACKAGE: &str = r"version: 1
resources:
  manual: {kind: manual, source: MANUAL.md, public: true}
  extra: {kind: manual, source: extra.md}
  run: {kind: command, source: COMMAND.md, public: true}
assets: [a.md, b.md]
";
const GUIDE: &str = r"---
name: guide
description: Look up examples.
sections:
  - {key: zulu, source: b.md, description: Last by name.}
  - {key: alpha, source: a.md, description: First by name.}
---
Unclosed {{ broken
";
const EXAMPLE: &str = "Example: /review --all {{ path }}\r\n";
const SECOND: &str = "## Some other heading\nKeep exactly.\n";

fn label() -> ResourceLabel {
    "@acme//guide:manual".parse().unwrap()
}

fn install(root: &Path) {
    let dir = root.join("guide");
    fs::create_dir(&dir).unwrap();
    for (name, text) in [
        ("package.yaml", PACKAGE),
        ("MANUAL.md", GUIDE),
        ("COMMAND.md", "Never run."),
        ("extra.md", "Private."),
        ("b.md", EXAMPLE),
        ("a.md", SECOND),
    ] {
        fs::write(dir.join(name), text).unwrap();
    }
}

fn alias(name: &str) -> ResourceAlias {
    ResourceAlias {
        name: name.parse().unwrap(),
        kind: ResourceKind::Manual,
    }
}

fn freeze(root: &Path) -> FrozenPackages {
    PackagePlan {
        hosts: vec![(
            "acme".parse().unwrap(),
            root.to_owned().try_into().unwrap(),
            Candidates::Immediate,
        )],
        aliases: vec![(alias("help"), label()), (alias("advice"), label())],
        ..PackagePlan::default()
    }
    .prepare(
        &SchedulerConfig::default(),
        &config_root(root),
        &Roots::new(root).unwrap(),
    )
    .unwrap()
    .freeze([])
    .unwrap()
}

fn check_content(store: &dyn ObjectStore, reference: ObjectRef, expected: &str) {
    let bytes = store.get(reference.as_digest()).unwrap().bytes;
    let request = decode_document(
        &bytes,
        SequentialIdGen::new().next_id(),
        CapabilityAction::Add,
    )
    .unwrap();
    assert!(request.tool_load.is_none());
    assert_eq!(
        request.item,
        Item::text(Role::User, format!("Capability guide:\n{expected}"))
    );
}

#[test]
fn original_bytes_and_keys_survive_relocation_and_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install(root);
    let packages = freeze(root);
    let store = MemoryObjectStore::new();
    let mut preamble = RequestPreamble::default();
    preamble.pin_packages(&store, &packages).unwrap();
    fs::write(root.join("guide/MANUAL.md"), "Edited").unwrap();
    fs::rename(root.join("guide"), root.join("old")).unwrap();
    let restored = preamble.load_packages(&store).unwrap().unwrap();
    let manual = restored.manual(&label()).unwrap();
    assert_eq!(manual.label(), &label());
    assert_eq!(
        manual.revision(),
        packages.revision(&label().package).unwrap()
    );
    assert!(!format!("{manual:?}").contains("broken"));
    let all = store_fragments(&store, &manual, None).unwrap();
    assert_eq!(all.len(), 3);
    for (reference, body) in all.iter().zip(["Unclosed {{ broken\n", EXAMPLE, SECOND]) {
        check_content(&store, *reference, body);
    }
    let one = "zulu".parse().unwrap();
    for spelling in ["help", "advice"] {
        let target = packages
            .prepared()
            .bindings()
            .lookup(&alias(spelling))
            .unwrap();
        let bound = packages.manual(target).unwrap();
        assert_eq!(
            store_fragments(&store, &bound, Some(&one)).unwrap(),
            [all[1]]
        );
    }
    assert!(store_fragments(&store, &manual, Some(&"missing".parse().unwrap())).is_err());
    let private = "@acme//guide:extra".parse().unwrap();
    let command = "@acme//guide:run".parse().unwrap();
    assert!(packages.manual(&private).is_err());
    assert!(packages.manual(&command).is_err());
    assert!(packages.manual_dependency(&command, &private).is_ok());
}

#[test]
fn invalid_declarations_and_sections_fail_as_a_unit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    install(root);
    for invalid in [
        "  ".to_owned(),
        "---\nname: guide".to_owned(),
        GUIDE.replace("alpha", "zulu"),
        GUIDE.replace("a.md", "b.md"),
        GUIDE.replace("a.md", "missing.md"),
        GUIDE.replace("a.md", "COMMAND.md"),
        GUIDE.replace("a.md", "../a.md"),
        GUIDE.replace("a.md", "package.yaml"),
        GUIDE.replace("key: alpha, ", ""),
        GUIDE.replace("source: a.md, ", ""),
        GUIDE.replace("First by name.", "''"),
        GUIDE.replace("Look up examples.", "\"two\\nlines\""),
        GUIDE.replace("name: guide", "parameters: {}"),
        GUIDE.replace("name: guide", "expand: true"),
        GUIDE.replace("name: guide", "allowed-tools: shell"),
        GUIDE.replace("name: guide", "script: secret-sentinel"),
    ] {
        fs::write(root.join("guide/MANUAL.md"), &invalid).unwrap();
        let error = freeze(root).manual(&label()).unwrap_err();
        assert!(!format!("{error:?}").contains("secret-sentinel"));
    }
    fs::write(root.join("guide/MANUAL.md"), GUIDE).unwrap();
    for bytes in [&[0xff][..], b"  \r\n"] {
        fs::write(root.join("guide/a.md"), bytes).unwrap();
        assert!(freeze(root).manual(&label()).is_err());
    }
}

#[test]
fn a_skill_is_the_original_single_object_even_when_omitted_for_space() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let marker = root.join("executed");
    let manifest = "---\nname: guide\ndescription: Read this.\nallowed-tools: shell\n---\n{{ broken\n/review\nsh scripts/run\n";
    let roots = ["winner", "loser"].map(|name| {
        let directory = root.join(name);
        let package = directory.join("guide");
        fs::create_dir_all(package.join("scripts")).unwrap();
        fs::write(
            package.join("scripts/run"),
            format!("touch '{}'", marker.display()),
        )
        .unwrap();
        fs::write(
            package.join("SKILL.md"),
            if name == "winner" {
                manifest.to_owned()
            } else {
                manifest.replace("broken", "shadow")
            },
        )
        .unwrap();
        Root {
            directory,
            boundary: root.clone(),
        }
    });
    let catalog = discover(&roots, &|_, _| Ok(()));
    let mut session = coverage::session();
    let store = session.store();
    let name = SkillName::new("guide").unwrap();
    let mut preamble = RequestPreamble::default();
    assert!(preamble.imported_manual(store, &name).unwrap().is_none());
    let recorded = preamble.index_skills(store, &catalog, 0).unwrap();
    assert!(preamble.capability_index().is_empty());
    let snapshot: Snapshot =
        serde_json::from_slice(&store.get(recorded.as_digest()).unwrap().bytes).unwrap();
    assert_eq!(snapshot.available[1].inclusion, Inclusion::Shadowed);
    fs::rename(roots[0].directory.join("guide"), root.join("removed")).unwrap();
    let replay: RequestPreamble = serde_json::from_slice(&preamble.to_bytes().unwrap()).unwrap();
    let origin = replay.imported_manual(store, &name).unwrap().unwrap();
    assert_eq!(origin.inclusion, Inclusion::OverLimit);
    assert_eq!(origin, snapshot.available[0]);
    assert_eq!(origin.package_root, roots[0].directory.join("guide"));
    check_content(store, origin.manual_ref, manifest);
    session.start_epoch(&replay).unwrap();
    let load = |s: &mut verona_core::session::Session| {
        s.load_imported_manual(&name, verona_model::refs::ActorRef::User)
            .unwrap()
    };
    assert_eq!(load(&mut session).len(), 1);
    assert_eq!(load(&mut session), Vec::<verona_model::id::EntryId>::new());
    let state = session.state();
    assert_eq!(state.grants.active().count(), 0);
    assert_eq!(state.attempts.attempts().count(), 0);
    let active = verona_model::capability::active(state.context.head().unwrap());
    assert!(!active.contains(&origin.manual_ref));
    assert_eq!(active.len(), 1);
    check_content(session.store(), *active.first().unwrap(), manifest);
    assert!(!marker.exists());
}

mod coverage;
mod omitting;
