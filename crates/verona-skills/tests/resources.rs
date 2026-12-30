//! Skill bundle resolution stays inside the selected package and host boundary.

#![cfg(test)]

use std::{fs, io::ErrorKind, path::Path};
use tempfile::tempdir;
use verona_model::id::ObjectRef;
use verona_skills::{
    load::{ResourceError, resolve_resource},
    snapshot::{Available, Inclusion},
};

const MOVED: &str = "the skill package moved outside its frozen location";
const NOT_INSIDE: &str = "the skill resource must be a regular file inside its package";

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
        let error = resolve_resource(&source, Path::new(bad)).unwrap_err();
        let relative = matches!(error, ResourceError::Relative);
        assert_eq!(relative, !matches!(bad, "references" | "missing"), "{bad}");
        if relative {
            assert_eq!(
                error.to_string(),
                "skill resources require a relative filename without parent components"
            );
        }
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
    let refusal = |name: &str| resolve_resource(&source, Path::new(name)).unwrap_err();
    assert!(matches!(refusal("alias/private"), ResourceError::NotInside));
    fs::rename(&source.package_root, root.join("old")).unwrap();
    std::os::unix::fs::symlink(&other, &source.package_root).unwrap();
    assert!(matches!(refusal("private"), ResourceError::Moved));
}

#[test]
fn a_refusal_says_whether_the_resource_or_its_package_is_at_fault() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut source = available(&root);
    let not_found = root.join("missing").canonicalize().unwrap_err().to_string();
    let refusal = |source: &Available, name: &str| {
        let error = resolve_resource(source, Path::new(name)).unwrap_err();
        if let ResourceError::Io(cause) = &error {
            assert_eq!(cause.kind(), ErrorKind::NotFound);
        }
        error.to_string()
    };
    assert_eq!(refusal(&source, "info.txt"), not_found);

    fs::create_dir_all(source.package_root.join("references")).unwrap();
    fs::write(source.package_root.join("info.txt"), "bundled").unwrap();
    assert_eq!(refusal(&source, "missing"), not_found);
    assert_eq!(refusal(&source, "references"), NOT_INSIDE);

    source.boundary = root.join("elsewhere");
    assert_eq!(refusal(&source, "info.txt"), not_found);
    fs::create_dir(&source.boundary).unwrap();
    assert_eq!(refusal(&source, "info.txt"), MOVED);
}

#[cfg(unix)]
#[test]
fn a_refused_link_gets_the_message_for_where_it_leads() {
    use std::os::unix::fs::symlink;
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let source = available(&root);
    let package = &source.package_root;
    let not_found = root.join("missing").canonicalize().unwrap_err().to_string();
    let refusal = |name: &str| {
        resolve_resource(&source, Path::new(name))
            .unwrap_err()
            .to_string()
    };
    fs::create_dir(package).unwrap();
    fs::write(root.join("private"), "outside").unwrap();
    symlink(root.join("private"), package.join("outside")).unwrap();
    symlink("nowhere", package.join("dangling")).unwrap();
    assert_eq!(refusal("outside"), NOT_INSIDE);
    assert_eq!(refusal("dangling"), not_found);

    // The package now leads to another directory inside the same boundary.
    fs::rename(package, root.join("old")).unwrap();
    symlink(root.join("old"), package).unwrap();
    assert_eq!(refusal("outside"), MOVED);
}
