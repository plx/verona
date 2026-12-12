//! Install the system-read profile, workspace grant and optional retry grant (#215, #240).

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

    let mut caps = CapabilitySet::new().block_network();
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
    Ok(caps)
}

pub(super) fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let caps = system()?;
    if let [option] = args.as_slice()
        && option == "--verona-nono-v1-probe"
    {
        Sandbox::apply_auto(&caps)?;
        println!("verona-nono-v1");
        return Ok(());
    }
    let [option, root, device, inode, extra @ .., line] = args.as_slice() else {
        return Err("invalid shell invocation".into());
    };
    let access = match option.to_str() {
        Some("--verona-nono-v1-write") => AccessMode::ReadWrite,
        Some("--verona-nono-v1-read") => AccessMode::Read,
        _ => return Err("unknown shell policy".into()),
    };

    let root = Path::new(root);
    let retry = match extra {
        [] => None,
        [flag, path, dev, ino] if flag == "--retry-write" && access == AccessMode::ReadWrite => {
            let path = Path::new(path);
            if root.starts_with(path)
                || path.starts_with(root)
                || env::current_exe()?.starts_with(path)
            {
                return Err("invalid sandbox retry directory".into());
            }
            Some((path, dev, ino))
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
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(line)
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    Sandbox::apply_auto(&caps)?;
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
