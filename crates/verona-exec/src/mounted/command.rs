//! Prepare one guest from trusted runtime settings and a command (#189).

use std::{collections::BTreeMap, ffi::OsString, path::Path, time::Duration};

use rustix::process::{getegid, geteuid};
use tempfile::TempDir;
use uuid::Uuid;
use verona_types::LOG_PRIVATE_ENV_VAR;

use super::{MountedEnvironment, Runtime, backend};
use crate::{
    env::{EnvResult, Environment},
    output::OutputLimit,
    process::{CommandSpec, Invocation, Stdin},
};

/// Creation and removal have their own output caps and deadlines. The guest
/// command keeps the caller's stdin, capture mode, limit, deadline and grace.
pub(super) struct Commands {
    pub(super) name: String,
    pub(super) create: CommandSpec,
    pub(super) execute: CommandSpec,
    pub(super) remove: CommandSpec,
    pub(super) list_guest: Option<CommandSpec>,
    // No runtime config or providers from the invoking user's home.
    pub(super) _home: TempDir,
}

impl Commands {
    pub(super) fn new(env: &MountedEnvironment, cwd: &Path, spec: CommandSpec) -> EnvResult<Self> {
        let root = env.roots().primary();
        let home = tempfile::tempdir().map_err(|e| backend(e.to_string()))?;
        if home.path().starts_with(root) {
            return Err(backend("place runtime scratch files outside the workspace"));
        }
        let name = format!("verona-{}", Uuid::now_v7());
        let stdin = matches!(spec.stdin, Stdin::Bytes(_));
        let args = guest_args(env, &spec)?;
        let (create, mut execute, remove, list_guest) = match &env.runtime {
            Runtime::Docker {
                executable,
                socket,
                user,
            } => {
                let cli = |args: Vec<OsString>| {
                    let mut endpoint = OsString::from("unix://");
                    endpoint.push(socket);
                    let prefix = [OsString::from("--host"), endpoint];
                    control(executable, home.path(), prefix.into_iter().chain(args))
                };
                let mut create = docker_create(root, cwd, &name, *user);
                let mut start = words(&["container", "start", "--attach"]);
                if stdin {
                    create.push("--interactive".into());
                    start.push("--interactive".into());
                }
                create.push(env.image.clone().into());
                create.extend(args);
                start.push(name.clone().into());
                (
                    cli(create),
                    cli(start),
                    cli(words(&["container", "rm", "--force", &name])),
                    Some(
                        cli(words(&[
                            "container",
                            "ls",
                            "--all",
                            "--quiet",
                            "--filter",
                            &format!("name={name}"),
                        ]))
                        .timeout(Duration::from_secs(5)),
                    ),
                )
            }
            Runtime::Microsandbox {
                executable,
                home: state,
            } => {
                let cli = |args| control(executable, home.path(), args).env("MSB_HOME", state);
                let create = words(&[
                    "create",
                    "--local",
                    "--quiet",
                    "--pull",
                    "never",
                    "--net",
                    "none",
                    "--name",
                    &name,
                    "--mount-dir",
                    &format!("{0}:{0}", root.display()),
                    &env.image,
                ]);
                let mut exec = words(&["exec", "--local", "--quiet", "--no-tty"]);
                if !stdin {
                    exec.push("--no-stdin".into());
                }
                exec.push("--workdir".into());
                exec.push(cwd.into());
                exec.extend(words(&[&name, "--", "/usr/bin/env"]));
                exec.extend(args);
                (
                    cli(create),
                    cli(exec),
                    cli(words(&["remove", "--local", "--quiet", "--force", &name])),
                    None,
                )
            }
        };
        execute.stdin = spec.stdin;
        execute.capture = spec.capture;
        execute.limit = spec.limit;
        execute.timeout = spec.timeout;
        execute.kill_grace = spec.kill_grace;
        Ok(Self {
            name,
            create,
            execute,
            remove,
            list_guest,
            _home: home,
        })
    }
}

fn docker_create(root: &Path, cwd: &Path, name: &str, user: Option<(u32, u32)>) -> Vec<OsString> {
    // The ordinary daemon preserves numeric ownership on bind
    // mounts. Match the caller without adding capabilities.
    let (uid, gid) = user.unwrap_or_else(|| (geteuid().as_raw(), getegid().as_raw()));
    let mut create = words(&[
        "container",
        "create",
        "--pull=never",
        "--network=none",
        "--cap-drop=ALL",
        "--user",
        &format!("{uid}:{gid}"),
        "--security-opt=no-new-privileges",
        "--name",
        name,
        "--mount",
        &format!("type=bind,src={0},dst={0}", root.display()),
        "--entrypoint",
        "/usr/bin/env",
        "--workdir",
    ]);
    create.push(cwd.into());
    create
}

fn control(program: &Path, home: &Path, args: impl IntoIterator<Item = OsString>) -> CommandSpec {
    CommandSpec::program(program, args)
        .cwd(home)
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .limit(OutputLimit::new(4096))
        .timeout(Duration::from_secs(45))
}

fn words(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

// Keep guest values out of the launcher environment. Use separate argv
// elements for everything, including the one explicitly requested shell line.
fn guest_args(env: &MountedEnvironment, spec: &CommandSpec) -> EnvResult<Vec<OsString>> {
    let mut changes = BTreeMap::new();
    for (key, value) in &spec.env {
        if key.is_empty() || key.as_encoded_bytes().contains(&b'=') {
            return Err(backend("invalid command environment variable name"));
        }
        changes.insert(
            key.as_os_str(),
            value.as_deref().filter(|_| !env.is_secret(key)),
        );
    }
    // Guest assignments travel in argv, separately from the scrubbed
    // launcher environment. Unset any image default or command override.
    changes.insert(std::ffi::OsStr::new(LOG_PRIVATE_ENV_VAR), None);
    let mut args = Vec::new();
    if spec.env_clear {
        args.push("-i".into());
    } else {
        for (key, value) in &changes {
            if value.is_none() {
                args.push("-u".into());
                args.push((*key).to_owned());
            }
        }
    }
    args.push("--".into());
    for (key, value) in changes {
        if let Some(value) = value {
            let mut assignment = key.to_owned();
            assignment.push("=");
            assignment.push(value);
            args.push(assignment);
        }
    }
    let program = spec.invocation.program();
    if program.is_empty() || program.as_encoded_bytes().contains(&b'=') {
        return Err(backend(
            "expected an executable name, not an environment assignment",
        ));
    }
    args.push(program.to_owned());
    match &spec.invocation {
        Invocation::Program { args: rest, .. } => args.extend_from_slice(rest),
        Invocation::Shell { shell, line } => {
            args.extend_from_slice(&shell.args);
            args.push(line.into());
        }
    }
    Ok(args)
}
