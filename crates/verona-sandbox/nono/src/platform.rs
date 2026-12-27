//! Install one shell or packaged tool profile (#215, #239, #240, #1591).

use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::Path,
    process::Command,
};

use nono::{AccessMode, CapabilitySet, Sandbox};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn system() -> Result<CapabilitySet> {
    let support = Sandbox::support_info();
    if !support.is_supported {
        return Err(support.details.into());
    }
    #[cfg(target_os = "linux")]
    if !Sandbox::detect_abi()?.has_truncate() {
        return Err("Linux Landlock ABI 3 or later is required for file truncation control".into());
    }

    let mut caps = CapabilitySet::new().block_network().block_dns();
    for dir in [
        "/bin",
        "/usr/bin",
        "/usr/lib",
        "/lib",
        "/lib64",
        "/System/Library",
    ] {
        if Path::new(dir).is_dir() {
            caps = caps.allow_path(dir, AccessMode::Read)?;
        }
    }
    // System curl initializes its TLS library even for local HTTP over
    // a Unix socket. Grant the configuration file alone, never TLS keys.
    let ssl = Path::new("/etc/ssl/openssl.cnf");
    if ssl.is_file() {
        caps = caps.allow_file(ssl, AccessMode::Read)?;
    }
    Ok(caps)
}

// The ordinary Linux auto mode can restrict just TCP on recent kernels.
// Keep non-Unix sockets blocked even on a call with a proxy (#239).
fn apply(caps: &CapabilitySet) -> Result<()> {
    #[cfg(target_os = "linux")]
    Sandbox::apply_seccomp(caps, nono::SeccompOpts::network_baseline())?;
    #[cfg(target_os = "macos")]
    Sandbox::apply_auto(caps)?;
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [option, rest @ ..] = args.as_slice()
        && option == "--verona-nono-v3-package"
    {
        isolate_stdio(&args)?;
        return package(system()?, rest);
    }
    let caps = system()?;
    if let [option] = args.as_slice()
        && option == "--verona-nono-v3-probe"
    {
        apply(&caps)?;
        println!("verona-nono-v3");
        return Ok(());
    }
    let [option, root, device, inode, extra @ .., line] = args.as_slice() else {
        return Err("invalid shell invocation".into());
    };
    let access = match option.to_str() {
        Some("--verona-nono-v3-write") => AccessMode::ReadWrite,
        Some("--verona-nono-v3-read") => AccessMode::Read,
        _ => return Err("unknown shell policy".into()),
    };

    let root = Path::new(root);
    // A network approval and a wider retry grant can never be combined.
    let (retry, proxy) = match extra {
        [] => (None, None),
        [flag, path]
            if flag == "--proxy"
                && access == AccessMode::ReadWrite
                && Path::new(path).is_absolute() =>
        {
            (None, Some(path))
        }
        [flag, path, dev, ino] if flag == "--retry-write" && access == AccessMode::ReadWrite => {
            let path = Path::new(path);
            if root.starts_with(path)
                || path.starts_with(root)
                || env::current_exe()?.starts_with(path)
            {
                return Err("invalid sandbox retry directory".into());
            }
            (Some((path, dev, ino)), None)
        }
        _ => return Err("unknown shell extension".into()),
    };
    let verify = || -> Result<()> {
        verify_directory(root, device, inode)?;
        if !env::current_dir()?.starts_with(root) {
            return Err("the working directory left the workspace".into());
        }
        if let Some((path, dev, ino)) = retry {
            verify_directory(path, dev, ino)?;
        }
        Ok(())
    };
    verify()?;
    let mut caps = caps.allow_path(root, access)?;
    if let Some((path, ..)) = retry {
        caps = caps.allow_path(path, AccessMode::ReadWrite)?;
    }
    // Recheck after nono resolves its path and before granting control.
    verify()?;
    #[expect(
        clippy::disallowed_methods,
        reason = "execs the confined shell in place of this worker, which verona-exec started and whose process tree and deadline it owns; the separately built worker links no Verona crate"
    )]
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(line)
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    if let Some(path) = proxy {
        caps = caps.allow_unix_socket(path, nono::UnixSocketMode::Connect)?;
        command.env("VERONA_PROXY", path);
    }
    apply(&caps)?;
    verify()?;
    Err(command.exec().into())
}

// An open descriptor can carry its earlier permission across the sandbox
// boundary. Some launchers pass extra descriptors to every child. Set
// close-on-exec and replace this worker once, before creating any grants.
// Recheck the actual descriptor table because setting the flags is
// best-effort. A caller forging argv[0] can only cause a refusal.
fn isolate_stdio(args: &[std::ffi::OsString]) -> Result<()> {
    const RECHECK: &str = "verona-nono-stdio";
    let mut count = 0;
    for entry in fs::read_dir("/dev/fd")? {
        let name = entry?.file_name();
        if !matches!(name.to_str(), Some("0" | "1" | "2")) {
            count += 1;
        }
    }
    // The directory iterator itself owns one descriptor.
    if count == 1 {
        return Ok(());
    }
    if env::args_os().next().as_deref() == Some(OsStr::new(RECHECK)) {
        return Err("unexpected inherited descriptor".into());
    }
    close_fds::set_fds_cloexec(3, &[]);
    // Use the running image directly on Linux. On macOS the worker is
    // installed by the host in a trusted location outside the checkout.
    #[cfg(target_os = "linux")]
    let worker = Path::new("/proc/self/exe");
    #[cfg(target_os = "macos")]
    let worker = env::current_exe()?;
    #[expect(
        clippy::disallowed_methods,
        reason = "replace this single-threaded worker in the same supervised process to verify descriptor cleanup before confinement"
    )]
    let mut command = Command::new(worker);
    Err(command.arg0(RECHECK).args(args).env_clear().exec().into())
}

// A package takes no workspace grant, retry or proxy. Only the private
// executable and an empty working directory supplement the system runtime.
fn package(caps: CapabilitySet, args: &[std::ffi::OsString]) -> Result<()> {
    let [
        cwd,
        device,
        inode,
        program,
        file_device,
        file_inode,
        fixed @ ..,
    ] = args
    else {
        return Err("invalid packaged invocation".into());
    };
    let cwd = Path::new(cwd);
    let program = Path::new(program);
    let verify = || -> Result<()> {
        verify_directory(cwd, device, inode)?;
        let file = fs::symlink_metadata(program)?;
        if env::current_dir()? != cwd
            || cwd.parent() != program.parent()
            || !file.is_file()
            || file.nlink() != 1
            || file.mode() & 0o222 != 0
            || file.mode() & 0o100 == 0
            || fs::canonicalize(program)? != program
            || file_device.to_str() != Some(&file.dev().to_string())
            || file_inode.to_str() != Some(&file.ino().to_string())
        {
            return Err("the staged executable or its directory changed".into());
        }
        Ok(())
    };
    verify()?;
    let caps = caps
        .allow_path(cwd, AccessMode::Read)?
        .allow_file(program, AccessMode::Read)?;
    verify()?;
    apply(&caps)?;
    verify()?;
    #[expect(
        clippy::disallowed_methods,
        reason = "execs the staged program in this supervised worker after confinement. The separately built worker links no Verona crate"
    )]
    let mut command = Command::new(program);
    Err(command.args(fixed).env_clear().exec().into())
}

fn verify_directory(root: &Path, device: &OsStr, inode: &OsStr) -> Result<()> {
    let meta = fs::metadata(root)?;
    if !root.is_absolute()
        || root.parent().is_none()
        || !meta.is_dir()
        || fs::canonicalize(root)? != root
        || device.to_str() != Some(&meta.dev().to_string())
        || inode.to_str() != Some(&meta.ino().to_string())
    {
        return Err("a sandbox directory changed before confinement".into());
    }
    Ok(())
}
