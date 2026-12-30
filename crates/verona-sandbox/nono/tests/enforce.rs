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
    fn create(name: &str) -> Self {
        let dir = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("verona-nono-test-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Bazel names the worker relative to the directory that the test starts in.
fn worker() -> PathBuf {
    std::path::absolute(env!("CARGO_BIN_EXE_verona-nono")).unwrap()
}

fn invoke(root: &Path, mode: &str, inode: u64, command: &str) -> Output {
    let meta = fs::metadata(root).unwrap();
    Command::new(worker())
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
    let f = Fixture::create("shell");
    let root = f.0.join("working tree λ");
    fs::create_dir(&root).unwrap();
    fs::write(f.0.join("sibling"), "keep").unwrap();
    symlink("../sibling", root.join("alias")).unwrap();
    let inode = fs::metadata(&root).unwrap().ino();

    for (mode, id) in [
        ("--unknown", inode),
        ("--verona-nono-v1-write", inode),
        ("--verona-nono-v2-write", inode),
        ("--verona-nono-v3-write", inode.wrapping_add(1)),
    ] {
        let result = invoke(&root, mode, id, "printf ran > unexpected");
        assert_eq!(result.status.code(), Some(125), "{result:?}");
        assert!(!root.join("unexpected").exists());
    }

    let extra = f.0.join("output");
    fs::create_dir(&extra).unwrap();
    let meta = fs::metadata(&extra).unwrap();
    let both = Command::new(worker())
        .current_dir(&root)
        .env_clear()
        .arg("--verona-nono-v3-write")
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
        "--verona-nono-v3-write",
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
        "--verona-nono-v3-read",
        inode,
        "/bin/cat inside && printf changed > inside",
    );
    assert_eq!(read.stdout, b"ok", "{read:?}");
    assert!(!read.status.success());
    assert_eq!(fs::read_to_string(root.join("inside")).unwrap(), "ok");
}

#[test]
fn a_staged_helper_has_an_empty_directory_and_no_workspace_or_shell_grant() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::create("package");
    let cwd = fixture.0.join("work");
    let program = fixture.0.join("program");
    let secret = fixture.0.join("elsewhere");
    fs::create_dir(&cwd).unwrap();
    fs::write(
        &program,
        include_bytes!("../../../verona-exec/tests/fixtures/packaged.sh"),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o500)).unwrap();
    fs::write(&secret, "private\n").unwrap();
    let directory = fs::metadata(&cwd).unwrap();
    let executable = fs::metadata(&program).unwrap();
    let literal = "$(printf wrong); \"quoted\"\nsecond line";
    let run = |file_id: u64| {
        Command::new(worker())
            .current_dir(&cwd)
            .env_clear()
            .env("OPENAI_API_KEY", "unavailable")
            .arg("--verona-nono-v3-package")
            .arg(&cwd)
            .arg(directory.dev().to_string())
            .arg(directory.ino().to_string())
            .arg(&program)
            .arg(executable.dev().to_string())
            .arg(file_id.to_string())
            .arg("isolated")
            .arg(&secret)
            .arg(literal)
            .output()
            .unwrap()
    };
    assert_eq!(
        run(executable.ino().wrapping_add(1)).status.code(),
        Some(125)
    );
    let result = run(executable.ino());
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        result.stdout,
        format!("{}\n{literal}", cwd.display()).as_bytes()
    );
    assert!(fs::read_dir(&cwd).unwrap().next().is_none());
    // The launcher need not be a Rust process. A descriptor without
    // close-on-exec must not give the helper access to another file.
    // The fixture fails if it can read the line through descriptor 9.
    let launcher = || {
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(&cwd)
            .env_clear()
            .arg("-c")
            .arg(r#"exec 9<"$1"; shift; exec "$@""#)
            .arg("launcher")
            .arg(&secret);
        command
    };
    let control = launcher()
        .arg(&program)
        .arg("isolated")
        .arg(&secret)
        .arg(literal)
        .output()
        .unwrap();
    assert_eq!(control.status.code(), Some(19), "{control:?}");
    let inherited = launcher()
        .arg(worker())
        .arg("--verona-nono-v3-package")
        .arg(&cwd)
        .arg(directory.dev().to_string())
        .arg(directory.ino().to_string())
        .arg(&program)
        .arg(executable.dev().to_string())
        .arg(executable.ino().to_string())
        .arg("isolated")
        .arg(&secret)
        .arg(literal)
        .output()
        .unwrap();
    assert!(inherited.status.success(), "{inherited:?}");
    assert_eq!(inherited.stdout, result.stdout);
}
