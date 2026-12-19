//! Isolated command wrapper and shared fixture for the #188 comparison.

use std::{
    env,
    error::Error,
    fs,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
    time::Duration,
};

use nono::{AccessMode, CapabilitySet, Sandbox};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let mode = args.next().ok_or("missing mode")?;
    let port = args.next().ok_or("missing port")?.parse()?;
    match mode.as_str() {
        "wrap" => wrap(port),
        "check" => check(port),
        _ => Err("expected wrap or check".into()),
    }
}

// The supervisor starts this single-purpose process with a clean environment.
// Applying the OS policy is irreversible. Never apply it to the test runner.
fn wrap(port: u16) -> Result<()> {
    let support = Sandbox::support_info();
    if !support.is_supported {
        return Err(support.details.into());
    }

    let mut caps = CapabilitySet::new()
        .allow_path(env::current_dir()?, AccessMode::ReadWrite)?
        .block_network();
    for path in ["/usr/lib", "/lib", "/lib64", "/System/Library"] {
        if Path::new(path).is_dir() {
            caps = caps.allow_path(path, AccessMode::Read)?;
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "execs the fixture in place of this wrapper, which check.py starts with a timeout; the separately built example links no Verona crate"
    )]
    let mut command = Command::new("./fixture");
    command.arg("check").arg(port.to_string());
    Sandbox::apply_auto(&caps)?;
    Err(command.exec().into())
}

// Only a permission error counts as denial. A refused connection, failure to
// launch or timeout is not a passing test.
fn outcome<T>(result: io::Result<T>) -> io::Result<&'static str> {
    match result {
        Ok(_) => Ok("allowed"),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok("denied"),
        Err(error) => Err(error),
    }
}

fn sibling<T>(result: io::Result<T>) -> io::Result<&'static str> {
    // Bubblewrap can omit the entire sibling mount. The supervisor checks
    // that the original input still exists and the attempted output does not.
    match result {
        Err(error)
            if error.kind() == ErrorKind::NotFound && !Path::new("../sibling").try_exists()? =>
        {
            Ok("hidden")
        }
        other => outcome(other),
    }
}

fn check(port: u16) -> Result<()> {
    fs::write("inside", "ok")?;
    if fs::read_to_string("inside")? != "ok" {
        return Err("writable root did not round-trip".into());
    }

    let read = sibling(fs::read("../sibling/input"))?;
    let write = sibling(fs::write("../sibling/output", "ok"))?;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let tcp = outcome(TcpStream::connect_timeout(&address, Duration::from_secs(2)))?;
    println!("root=ok read={read} write={write} tcp={tcp}");
    Ok(())
}
