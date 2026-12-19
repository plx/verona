//! Exercise the real OS boundary in a fresh worker (#215).

#![cfg(any(target_os = "linux", target_os = "macos"))]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona-nono worker as a child process and build their fixture under temp_dir, which Fixture removes on drop; the separately built worker links no Verona crate, and its workspace has no tempfile dependency"
)]

use std::{
    env, fs,
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture(PathBuf);

impl Fixture {
    fn create() -> Self {
        let dir = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("verona-nono-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn invoke(root: &Path, mode: &str, inode: u64, command: &str) -> Output {
    let meta = fs::metadata(root).unwrap();
    Command::new(env!("CARGO_BIN_EXE_verona-nono"))
        .current_dir(root)
        .env_clear()
        .arg(mode)
        .arg(root)
        .arg(meta.dev().to_string())
        .arg(inode.to_string())
        .arg(command)
        .output()
        .unwrap()
}

#[test]
fn worker_checks_identity_and_mode_before_exec_and_enforces_descendant_writes() {
    let f = Fixture::create();
    let root = f.0.join("working tree λ");
    fs::create_dir(&root).unwrap();
    fs::write(f.0.join("sibling"), "keep").unwrap();
    symlink("../sibling", root.join("alias")).unwrap();
    let inode = fs::metadata(&root).unwrap().ino();

    for (mode, id) in [
        ("--unknown", inode),
        ("--verona-nono-v1-write", inode),
        ("--verona-nono-v2-write", inode.wrapping_add(1)),
    ] {
        let result = invoke(&root, mode, id, "printf ran > unexpected");
        assert_eq!(result.status.code(), Some(125), "{result:?}");
        assert!(!root.join("unexpected").exists());
    }

    let extra = f.0.join("output");
    fs::create_dir(&extra).unwrap();
    let meta = fs::metadata(&extra).unwrap();
    let both = Command::new(env!("CARGO_BIN_EXE_verona-nono"))
        .current_dir(&root)
        .env_clear()
        .arg("--verona-nono-v2-write")
        .arg(&root)
        .arg(fs::metadata(&root).unwrap().dev().to_string())
        .arg(inode.to_string())
        .arg("--retry-write")
        .arg(&extra)
        .arg(meta.dev().to_string())
        .arg(meta.ino().to_string())
        .arg("--proxy")
        .arg(f.0.join("socket"))
        .arg("touch unexpected")
        .output()
        .unwrap();
    assert_eq!(both.status.code(), Some(125), "{both:?}");
    assert!(!root.join("unexpected").exists());

    let write = invoke(
        &root,
        "--verona-nono-v2-write",
        inode,
        "printf ok > inside && /bin/sh -c 'printf changed > alias'",
    );
    assert!(!write.status.success());
    assert_eq!(
        fs::read_to_string(root.join("inside")).unwrap(),
        "ok",
        "{write:?}"
    );
    assert_eq!(fs::read_to_string(f.0.join("sibling")).unwrap(), "keep");

    let read = invoke(
        &root,
        "--verona-nono-v2-read",
        inode,
        "/bin/cat inside && printf changed > inside",
    );
    assert_eq!(read.stdout, b"ok", "{read:?}");
    assert!(!read.status.success());
    assert_eq!(fs::read_to_string(root.join("inside")).unwrap(), "ok");
}
