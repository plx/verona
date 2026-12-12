//! Host boundary and mode-to-policy invariants for the shell sandbox (#215).

use super::*;
use proptest::prelude::*;
use std::{fs, os::unix::fs::symlink, sync::Arc};
use verona_exec::local::LocalEnvironment;

#[test]
fn worker_must_be_absolute_and_separate_from_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    let local = root.join("worker");
    let alias = dir.path().join("alias");
    fs::create_dir(&root).unwrap();
    fs::write(&local, b"").unwrap();
    symlink(&local, &alias).unwrap();
    for path in [
        local,
        alias,
        dir.path().join("missing"),
        root.clone(),
        "relative".into(),
    ] {
        assert!(Sandbox::new(&root, &path).is_err());
    }
    assert!(Sandbox::new(Path::new("/"), Path::new("/bin/sh")).is_err());
    assert!(Settings::default().configured(&root).unwrap().is_none());
}

proptest! {
    #[test]
    fn the_mode_never_expands_the_workspace(
        mode in proptest::sample::select(Mode::ALL.to_vec()),
        name in "[a-zA-Z0-9 '$()_-]{1,28}",
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        let sandbox = Sandbox::new(&root, Path::new("/bin/sh")).unwrap();
        let env = Arc::new(LocalEnvironment::new(&root).unwrap());
        let binding = sandbox.bind(env, mode);
        let args = binding.shell.args;
        prop_assert_eq!(args.len(), 4);
        let canonical = root.canonicalize().unwrap();
        prop_assert_eq!(&args[1], canonical.as_os_str());
        prop_assert_eq!(&args[1], binding.root.as_os_str());
        let expected = if mode == Mode::Plan { "--verona-nono-v1-read" } else { "--verona-nono-v1-write" };
        prop_assert_eq!(&args[0], expected);
    }
}
