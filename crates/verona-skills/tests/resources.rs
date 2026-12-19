//! Skill bundle resolution stays inside the selected package and host boundary.

#![cfg(test)]

use std::{fs, path::Path};
use tempfile::tempdir;
use verona_model::id::ObjectRef;
use verona_skills::{
    load::resolve_resource,
    snapshot::{Available, Inclusion},
};

fn available(root: &Path) -> Available {
    Available {
        name: "guide".parse().expect("valid skill name"),
        description: "Guide.".into(),
        path: root.join("guide/SKILL.md"),
        package_root: root.join("guide"),
        boundary: root.into(),
        manual_ref: ObjectRef::of(b"guide"),
        inclusion: Inclusion::Listed,
    }
}

#[test]
fn validates_relative_resource_paths_before_the_normal_read_tool() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let source = available(&root);
    fs::create_dir_all(source.package_root.join("references")).unwrap();
    let file = source.package_root.join("references/info.txt");
    fs::write(&file, "bundled").unwrap();
    assert_eq!(
        resolve_resource(&source, Path::new("references/info.txt")).unwrap(),
        file
    );
    for bad in [
        "",
        "/etc/hosts",
        "../other",
        "references/../SKILL.md",
        "references",
        "missing",
    ] {
        assert!(resolve_resource(&source, Path::new(bad)).is_err(), "{bad}");
    }
}

#[cfg(unix)]
#[test]
fn refuses_links_leaving_the_package_and_a_redirected_package_root() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let source = available(&root);
    fs::create_dir(&source.package_root).unwrap();
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("private"), "outside").unwrap();
    std::os::unix::fs::symlink(&other, source.package_root.join("alias")).unwrap();
    assert!(resolve_resource(&source, Path::new("alias/private")).is_err());
    fs::rename(&source.package_root, root.join("old")).unwrap();
    std::os::unix::fs::symlink(&other, &source.package_root).unwrap();
    assert!(resolve_resource(&source, Path::new("private")).is_err());
}
