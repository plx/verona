//! Static discovery and file capture fixtures (#1579).

#![cfg(unix)]
use super::*;
use crate::canonical::CanonicalPath;
use std::path::{Path, PathBuf};

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap().join("reader");
    fs::create_dir(&dir).unwrap();
    (temp, dir)
}

fn discover(root: &Path, candidates: Candidates) -> Result<PackageInventory, PackageError> {
    let directory = AbsolutePath::try_from(root.to_owned()).map_err(io::Error::other)?;
    PackageInventory::discover(&[PackageSource::host(
        ResourceRoot::new("acme")?,
        &directory,
        candidates,
    )?])
}

fn immediate(root: &Path) -> Result<PackageInventory, PackageError> {
    discover(root, Candidates::Immediate)
}

fn label(name: &str) -> ResourceLabel {
    format!("@acme//reader:{name}").parse().unwrap()
}

#[test]
fn explicit_inventory_replaces_inference_without_opening_undeclared_files() {
    let (root, dir) = fixture();
    fs::write(dir.join("MANUAL.md"), "{{ broken").unwrap();
    let manual = immediate(root.path()).unwrap();
    assert_eq!(
        manual.source(&label("manual")),
        Some(b"{{ broken".as_slice())
    );
    let marker = dir.join("was-executed");
    let helper = dir.join("helper");
    fs::write(
        &helper,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(dir.join("one.yaml"), "first").unwrap();
    fs::write(dir.join("two.yaml"), "second").unwrap();
    fs::create_dir(dir.join("fixtures")).unwrap();
    fs::write(dir.join("fixtures/package.yaml"), "bad").unwrap();
    // Even a conventional source which would fail to load is ignored.
    fs::create_dir(dir.join("COMMAND.md")).unwrap();
    fs::write(
        dir.join(MANIFEST),
        r"
version: 1
resources:
  first: {kind: tool, source: one.yaml, public: true}
  second: {kind: tool, source: two.yaml}
assets: [helper]
",
    )
    .unwrap();
    let inventory = immediate(root.path()).unwrap();
    assert_eq!(inventory.packages.len(), 1);
    let package = &inventory.packages[&label("first").package];
    assert_eq!(package.files.len(), 4);
    assert_eq!(inventory.source(&label("first")), Some(b"first".as_slice()));
    assert!(inventory.source(&label("manual")).is_none());
    assert!(!marker.exists());
    assert!(!format!("{inventory:?}").contains("was-executed"));
    let bindings = inventory.bindings([]).unwrap();
    let second = label("second");
    assert_eq!(
        bindings.resolve(
            None,
            ResourceRef::Absolute(second.clone()),
            ResourceKind::Tool
        ),
        Err(BindingError::Private)
    );
    assert_eq!(
        bindings.resolve(
            Some(&second.package),
            ":second".parse().unwrap(),
            ResourceKind::Tool
        ),
        Ok(second)
    );
}

#[test]
fn malformed_manifests_do_not_fall_back_or_quote_private_input() {
    let (root, dir) = fixture();
    fs::write(dir.join("MANUAL.md"), "must not win").unwrap();
    let item = "a: {kind: manual, source: MANUAL.md}";
    for yaml in [
        format!("version: 1\nversion: 1\nresources: {{{item}}}"),
        format!("version: 1\nresources:\n  {item}\n  {item}"),
        format!("version: 2\nresources: {{{item}}}"),
        format!("version: 1\nrequired: [private-value]\nresources: {{{item}}}"),
        format!("version: 1\nresources: {{{item}}}\n---\nversion: 1"),
        "version: 1\nresources: {a: {kind: private-value, source: MANUAL.md}}".into(),
        "version: 1\nresources: {a: {kind: tool, source: absent}}".into(),
        "version: 1\nresources: {a: {kind: tool, kind: view, source: MANUAL.md}}".into(),
        "version: 1\nresources: {a: {kind: tool, source: ../file}}".into(),
        "version: 1\nresources: {a: {kind: tool, source: !include private-value}}".into(),
        "version: 1\nresources: {}".into(),
    ] {
        fs::write(dir.join(MANIFEST), &yaml).unwrap();
        let failure = immediate(root.path()).unwrap_err();
        assert!(!format!("{failure:?}").contains("private-value"), "{yaml}");
    }
}

#[test]
fn only_explicitly_selected_nested_packages_are_discovered() {
    let (root, dir) = fixture();
    let nested = dir.join("internal");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("MANUAL.md"), "guide").unwrap();
    assert!(immediate(root.path()).unwrap().packages.is_empty());
    let named = Candidates::Named(vec!["reader/internal".parse().unwrap()]);
    assert!(matches!(
        discover(root.path(), named.clone()),
        Err(PackageError::Missing)
    ));
    fs::write(
        nested.join(MANIFEST),
        "version: 1\nresources: {guide: {kind: manual, source: MANUAL.md}}",
    )
    .unwrap();
    assert_eq!(discover(root.path(), named).unwrap().packages.len(), 1);
    fs::write(
        dir.join(MANIFEST),
        "version: 1\nresources: {guide: {kind: manual, source: internal/MANUAL.md}}",
    )
    .unwrap();
    assert!(matches!(immediate(root.path()), Err(PackageError::Nested)));
}

#[cfg(unix)]
#[test]
fn a_link_must_stay_inside_even_when_the_last_hop_returns() {
    use std::os::unix::fs::symlink;
    let (root, dir) = fixture();
    let file = dir.join("MANUAL.md");
    let target = dir.join("body");
    fs::write(&target, "ok").unwrap();
    symlink("body", &file).unwrap();
    assert_eq!(
        immediate(root.path()).unwrap().source(&label("manual")),
        Some(b"ok".as_slice())
    );
    let outside = tempfile::tempdir().unwrap();
    let link = outside.path().canonicalize().unwrap().join("back");
    symlink(&target, &link).unwrap();
    fs::remove_file(&file).unwrap();
    symlink(&link, &file).unwrap();
    assert!(matches!(immediate(root.path()), Err(PackageError::Outside)));
    fs::remove_file(&link).unwrap();
    fs::write(&link, "outside").unwrap();
    assert!(matches!(immediate(root.path()), Err(PackageError::Outside)));
    fs::remove_file(&file).unwrap();
    symlink("MANUAL.md", &file).unwrap();
    assert!(immediate(root.path()).is_err());
}

#[cfg(unix)]
#[test]
fn special_files_and_files_replaced_after_check_are_refused() {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let (root, dir) = fixture();
    let file = dir.join("MANUAL.md");
    let _listener = UnixListener::bind(&file).unwrap();
    assert!(matches!(
        immediate(root.path()),
        Err(PackageError::FileType)
    ));
    fs::remove_file(&file).unwrap();
    fs::write(&file, "old").unwrap();
    fs::write(dir.join("other"), "new").unwrap();
    let swap = |path: &Path, _: &CanonicalPath| {
        if path == file {
            fs::remove_file(path)?;
            symlink("other", path)?;
        }
        Ok(())
    };
    let project = verona_testkit::checkout::config_root(root.path());
    let source = PackageSource::project(
        &project,
        &"reader".parse().unwrap(),
        Candidates::Immediate,
        &swap,
    )
    .unwrap();
    assert!(
        capture::read(
            &source.boundary,
            &PackageFile::new("MANUAL.md").unwrap(),
            source.gate,
            &mut Budget::default(),
            FILE_LIMIT
        )
        .is_err()
    );
}

#[test]
fn discovery_caps_bytes_entries_depth_and_file_count() {
    let (root, dir) = fixture();
    let file = dir.join("MANUAL.md");
    fs::File::create(&file)
        .unwrap()
        .set_len(FILE_LIMIT.get() + 1)
        .unwrap();
    assert!(matches!(immediate(root.path()), Err(PackageError::Limit)));
    assert!(matches!(
        discover(
            root.path(),
            Candidates::Named(vec!["reader".parse().unwrap(); MAX_ENTRIES + 1])
        ),
        Err(PackageError::Limit)
    ));
    assert!(matches!(
        PackageFile::new(format!("{}file", "a/".repeat(MAX_DEPTH))),
        Err(PackageError::Limit)
    ));
    for invalid in [
        "", "/file", "a/", "a//b", "a/../b", "a/./b", "C:/file", "a\\b",
    ] {
        assert!(PackageFile::new(invalid).is_err(), "{invalid}");
    }
    fs::write(file, "abcd").unwrap();
    let boundary = PathBoundary::resolve(&dir).unwrap();
    for mut budget in [
        Budget {
            files: MAX_FILES,
            ..Budget::default()
        },
        Budget {
            bytes: MAX_BYTES.get() - 3,
            ..Budget::default()
        },
    ] {
        assert!(matches!(
            capture::read(
                &boundary,
                &PackageFile::new("MANUAL.md").unwrap(),
                None,
                &mut budget,
                FILE_LIMIT
            ),
            Err(PackageError::Limit)
        ));
    }
}

#[test]
fn project_selection_requires_a_policy_even_for_host_supplied_aliases() {
    let (root, dir) = fixture();
    let directory = AbsolutePath::try_from(root.path().to_owned()).unwrap();
    assert!(matches!(
        PackageSource::host(
            "workspace".parse().unwrap(),
            &directory,
            Candidates::Immediate
        ),
        Err(PackageError::Workspace)
    ));
    let project = verona_testkit::checkout::config_root(root.path());
    let deny = |_: &Path, _: &CanonicalPath| Err(io::ErrorKind::PermissionDenied.into());
    assert!(matches!(
        PackageSource::project(&project, &"reader".parse().unwrap(), Candidates::Immediate, &deny),
        Err(PackageError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied
    ));
    let marker = dir.join(MANIFEST);
    fs::write(&marker, "version: 1\nresources: {}").unwrap();
    assert!(matches!(immediate(&marker), Err(PackageError::FileType)));
}

#[test]
fn imports_use_explicit_labels_and_assets_are_checked_without_an_export() {
    let (root, dir) = fixture();
    let manifest = dir.join(MANIFEST);
    let text = r#"
version: 1
resources:
  reader:
    kind: tool
    source: tool.yaml
    dependencies: [{kind: schema, label: ":params"}]
  params: {kind: schema, source: input.json}
assets: [bin/reader]
"#;
    fs::write(&manifest, text).unwrap();
    fs::write(dir.join("tool.yaml"), "description: read").unwrap();
    fs::write(dir.join("input.json"), "{}").unwrap();
    assert!(matches!(immediate(root.path()), Err(PackageError::Missing)));
    fs::create_dir(dir.join("bin")).unwrap();
    fs::write(dir.join("bin/reader"), [0xff, 0x00]).unwrap();
    let inventory = immediate(root.path()).unwrap();
    let id = label("reader");
    let p = &inventory.packages()[&id.package];
    let deps = &p.resources()[&id.name].dependencies;
    assert_eq!(deps.len(), 1);
    assert_eq!(
        deps[0].label.clone().expand(Some(&id.package)).unwrap(),
        label("params")
    );
    assert_eq!(
        p.asset(&"bin/reader".parse().unwrap()).unwrap(),
        [0xff, 0x00]
    );
    assert_eq!(p.asset(&MANIFEST.parse().unwrap()), None);
    assert_eq!(p.asset(&"input.json".parse().unwrap()), None);
    fs::write(
        &manifest,
        text.replace("[bin/reader]", "[bin/reader, bin/reader]"),
    )
    .unwrap();
    assert!(matches!(
        immediate(root.path()),
        Err(PackageError::Duplicate)
    ));
}

#[test]
fn native_declaration_decoding_is_bounded_and_never_expands_yaml() {
    type Fields = BTreeMap<String, String>;
    for bytes in [
        b"name: a\nname: b".as_slice(),
        b"name: &x secret\ncopy: *x",
        b"name: hidden\n---\nname: replaced",
        b"name: !!unknown hidden",
        b"name: \xff",
    ] {
        assert!(matches!(
            decode_manifest::<Fields>(bytes),
            Err(PackageError::Manifest)
        ));
    }
    let large = vec![b'x'; 64 * 1024 + 1];
    assert!(matches!(
        decode_manifest::<String>(&large),
        Err(PackageError::Limit)
    ));
    assert_eq!(
        decode_manifest::<Fields>(b"name: reader").unwrap()["name"],
        "reader"
    );
}

#[test]
fn restoration_requires_the_exact_source_and_candidate_selection() {
    let (root, dir) = fixture();
    fs::write(dir.join("MANUAL.md"), "literal").unwrap();
    let inventory = immediate(root.path()).unwrap();
    let id = label("manual").package;
    let package = &inventory.packages[&id];
    let capture = || CapturedPackage {
        id: id.clone(),
        directory: package.directory.clone(),
        files: package.files.clone(),
    };
    let roots = |selection| {
        let mut roots = inventory.roots.clone();
        roots.get_mut(&id.root).unwrap().candidates = selection;
        roots
    };
    let named = |paths| roots(Candidates::Named(paths));
    drop(root); // Restoration cannot rely on checking a live directory.
    PackageInventory::restore(inventory.roots.clone(), [capture()]).unwrap();
    PackageInventory::restore(named(vec![id.path.clone()]), [capture()]).unwrap();

    let mut wrong = capture();
    wrong.directory = AbsolutePath::try_from(dir.with_file_name("other")).unwrap();
    assert!(matches!(
        PackageInventory::restore(inventory.roots.clone(), [wrong]),
        Err(PackageError::Provenance)
    ));

    let mut nested = capture();
    nested.id.path = "other/reader".parse().unwrap();
    nested.directory = AbsolutePath::try_from(dir.with_file_name("other").join("reader")).unwrap();
    assert!(matches!(
        PackageInventory::restore(inventory.roots.clone(), [nested]),
        Err(PackageError::Provenance)
    ));

    for paths in [
        Vec::new(),
        vec!["other".parse().unwrap()],
        vec![id.path.clone(), id.path.clone()],
        vec!["other".parse().unwrap(), id.path.clone()],
    ] {
        assert!(matches!(
            PackageInventory::restore(named(paths), [capture()]),
            Err(PackageError::Provenance)
        ));
    }
    assert!(matches!(
        PackageInventory::restore(named(vec![id.path.clone()]), []),
        Err(PackageError::Provenance)
    ));
    let mut empty = roots(Candidates::Immediate);
    empty.get_mut(&id.root).unwrap().origin = PackageOrigin::Project;
    assert!(matches!(
        PackageInventory::restore(empty, []),
        Err(PackageError::Workspace)
    ));
}
