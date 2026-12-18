//! Install the workspace profile with at most one extension (#215, #239, #240).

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
    let caps = system()?;
    if let [option] = args.as_slice()
        && option == "--verona-nono-v2-probe"
    {
        apply(&caps)?;
        println!("verona-nono-v2");
        return Ok(());
    }
    let [option, root, device, inode, extra @ .., line] = args.as_slice() else {
        return Err("invalid shell invocation".into());
    };
    let access = match option.to_str() {
        Some("--verona-nono-v2-write") => AccessMode::ReadWrite,
        Some("--verona-nono-v2-read") => AccessMode::Read,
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
