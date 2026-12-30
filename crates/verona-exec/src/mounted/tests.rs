//! Offline tests for mounted execution, including cancellation during creation (#189).

use std::{fs, os::unix::fs::symlink, time::Duration};

use proptest::prelude::*;
use tempfile::TempDir;

use super::*;
use crate::{
    env::never_cancel,
    output::{CaptureMode, CapturedStreams, OutputLimit},
    process::{Invocation, Outcome},
};
use verona_testkit::executable::write_executable;
use verona_types::error::ErrorChain;

struct Fixture {
    temp: TempDir,
    env: MountedEnvironment,
    state: PathBuf,
}

// Exercise the real process manager. Only the external msb executable is a
// fixture. No command supplied by the test is interpreted by this script.
impl Fixture {
    fn new() -> Self {
        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("root");
        let state = parent.path().join("state");
        fs::create_dir(&root).expect("workspace");
        fs::create_dir(&state).expect("state");
        let cli = parent.path().join("launcher");
        write_executable(
            &cli,
            r#"#!/bin/sh
set -eu
cd "$MSB_HOME"
case "$1" in
    create)
        touch creating
        if [ -e refuse ]; then exit 19; fi
        while [ -e hold ]; do sleep 0.01; done
        touch created
        if [ -e partial ]; then exit 23; fi ;;
    exec)
        touch dispatched
        if [ -e wait ]; then sleep 60; fi
        printf 123456789abcdef ;;
    remove)
        test -e created
        echo "$5" >> attempts
        if [ -e busy ]; then exit 42; fi
        if [ -e transient ] && [ ! -e retried ]; then touch retried; exit 23; fi
        touch removed ;;
    *) exit 17 ;;
esac
"#,
        )
        .expect("launcher");
        let alias = parent.path().join("msb");
        symlink(&cli, &alias).expect("launcher alias");
        let env = MountedEnvironment::new(
            root,
            Runtime::Microsandbox {
                executable: alias,
                home: state.clone(),
            },
            "alpine:3.20",
        )
        .expect("mounted environment");
        Self {
            temp: parent,
            env,
            state,
        }
    }

    fn mark(&self, name: &str) {
        fs::write(self.state.join(name), b"").expect("marker");
    }

    async fn wait_for(&self, name: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.state.join(name).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("guest lifecycle marker");
    }

    async fn run(&self) -> EnvResult<ProcessOutput> {
        self.env
            .run(
                CommandSpec::shell("echo fixture")
                    .limit(OutputLimit::new(8))
                    .capture(CaptureMode::Combined),
                never_cancel(),
            )
            .await
    }
}

#[tokio::test]
async fn workspace_checks_precede_launch_and_reject_external_links() {
    let f = Fixture::new();
    let env = &f.env;
    let root = env.roots().primary();
    symlink(&f.state, root.join("link")).expect("link");
    assert!(matches!(
        env.read(Path::new("link/example")).await,
        Err(EnvError::EscapesRoots { .. })
    ));
    env.write_atomic(Path::new("file"), b"hello")
        .await
        .expect("write");
    let run = |p| env.run(CommandSpec::shell("true").cwd(p), never_cancel());
    assert!(matches!(
        run("..").await,
        Err(EnvError::OutsideRoots { .. })
    ));
    assert!(matches!(
        run("missing").await,
        Err(EnvError::NotFound { .. })
    ));
    assert!(matches!(
        run("link").await,
        Err(EnvError::EscapesRoots { .. })
    ));
    assert!(matches!(
        run("file").await,
        Err(EnvError::NotADirectory { .. })
    ));
    assert!(!f.state.join("creating").exists());
    assert_eq!(
        env.read_prefix(Path::new("file"), 2).await.expect("prefix"),
        b"he"
    );
    assert_eq!(env.id(), env.clone().id());
    assert_ne!(env.id(), Fixture::new().env.id());
    assert!(env.has_host_files());
    assert!(!env.probes_login());
}

#[test]
fn runtime_paths_cannot_come_from_the_mounted_directory() {
    let f = Fixture::new();
    let root = f.env.roots().primary();
    let path = root.join("runtime");
    fs::write(&path, b"nothing").expect("runtime");
    let runtime = Runtime::Microsandbox {
        executable: path,
        home: f.state.clone(),
    };
    assert!(MountedEnvironment::new(root, runtime, "alpine:3.20").is_err());
    let candidate = root.join("root:other");
    fs::create_dir(&candidate).expect("directory");
    assert!(MountedEnvironment::new(candidate, f.env.runtime, "alpine:3.20").is_err());
}

#[tokio::test]
async fn response_is_bounded_and_delivered_only_after_cleanup() {
    let f = Fixture::new();
    let result = f.run().await.expect("launch");
    assert!(result.success());
    assert!(f.state.join("removed").exists());
    let CapturedStreams::Combined(output) = result.output else {
        panic!("expected combined output")
    };
    assert_eq!(output.total_bytes(), 15);
    assert_eq!(output.omitted_bytes(), 7);
}

#[tokio::test]
async fn failed_create_does_not_run_and_failed_teardown_never_reports_success() {
    let refused = Fixture::new();
    refused.mark("refuse");
    assert!(matches!(refused.run().await, Err(EnvError::Backend(_))));
    assert!(!refused.state.join("dispatched").exists());
    let partial = Fixture::new();
    partial.mark("partial");
    let err = partial.run().await.expect_err("failed after registration");
    assert!(
        ErrorChain::new(&err)
            .to_string()
            .contains("creation failed")
    );
    assert!(partial.state.join("removed").exists());
    assert!(!partial.state.join("dispatched").exists());
    let busy = Fixture::new();
    busy.mark("busy");
    let err = busy.run().await.expect_err("removal failed");
    assert!(ErrorChain::new(&err).to_string().contains("removal"));
    assert!(busy.state.join("dispatched").exists());
    assert_eq!(
        fs::read_to_string(busy.state.join("attempts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test aborts and awaits the caller"
)]
async fn dropping_during_creation_finishes_teardown_without_execution() {
    let f = Fixture::new();
    f.mark("hold");
    let env = f.env.clone();
    let caller =
        tokio::spawn(async move { env.run(CommandSpec::shell("true"), never_cancel()).await });
    f.wait_for("creating").await;
    caller.abort();
    assert!(caller.await.expect_err("aborted").is_cancelled());
    fs::remove_file(f.state.join("hold")).expect("release");
    f.wait_for("removed").await;
    assert!(!f.state.join("dispatched").exists());
}

#[tokio::test]
#[expect(clippy::disallowed_methods, reason = "the test awaits the caller")]
async fn time_in_creation_counts_toward_the_command_budget() {
    let f = Fixture::new();
    f.mark("hold");
    let env = f.env.clone();
    let caller = tokio::spawn(async move {
        env.run(
            CommandSpec::shell("true").timeout(Duration::from_millis(1)),
            never_cancel(),
        )
        .await
    });
    f.wait_for("creating").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    fs::remove_file(f.state.join("hold")).expect("release");
    let result = caller.await.expect("join").expect("timeout");
    assert_eq!(result.outcome, Outcome::TimedOut);
    assert!(!f.state.join("dispatched").exists());
    assert!(f.state.join("removed").exists());
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test aborts and awaits the caller"
)]
async fn dropping_an_active_command_still_cleans_up() {
    let f = Fixture::new();
    f.mark("wait");
    let env = f.env.clone();
    let caller =
        tokio::spawn(async move { env.run(CommandSpec::shell("true"), never_cancel()).await });
    f.wait_for("dispatched").await;
    caller.abort();
    assert!(caller.await.expect_err("aborted").is_cancelled());
    f.wait_for("removed").await;
}

proptest! {
    #[test]
    fn untrusted_words_stay_after_the_guest_boundary(line in "[^\\x00]{0,100}") {
        let f = Fixture::new();
        let root = f.env.roots().primary();
        let spec = CommandSpec::shell(&line)
            .env("EXAMPLE", "old")
            .env("EXAMPLE", "fixed value")
            .env("OPENAI_API_KEY", "fixture-only");
        let c = command::Commands::new(&f.env, root, spec).expect("commands");
        prop_assert_eq!(Path::new(c.execute.invocation.program()).file_name(), Some(OsStr::new("msb")));
        let Invocation::Program { args, .. } = &c.execute.invocation else { panic!("the command runs a program") };
        let boundary = args.iter().position(|arg| arg == "--").expect("guest boundary");
        prop_assert_eq!(args[boundary + 1].as_os_str(), OsStr::new("/usr/bin/env"));
        prop_assert!(args[boundary + 2..].windows(2)
            .any(|pair| pair[0] == "-u" && pair[1] == verona_types::LOG_PRIVATE_ENV_VAR));
        prop_assert_eq!(args.last().expect("line"), OsStr::new(&line));
        prop_assert_eq!(args[args.len()-2].as_os_str(), OsStr::new("-c"));
        prop_assert!(args.iter().any(|a| a=="EXAMPLE=fixed value"));
        prop_assert!(!args[..args.len()-1].iter().any(|a| a=="EXAMPLE=old" || a=="OPENAI_API_KEY=fixture-only"));
        prop_assert!(c.execute.env_clear);
        prop_assert!(c.execute.env.iter().all(|(key,_)| key!="EXAMPLE" && key!="OPENAI_API_KEY"));
    }

    #[test]
    fn image_references_never_accept_launcher_options_or_host_paths(s in "[a-z0-9]{1,36}") {
        let image = format!("registry.local:5000/team/{s}:tag");
        prop_assert!(image_name(&image));
        for invalid in [format!("--{s}"),format!("/{s}"), format!("../{s}"),format!("{s}/../file"),format!("{s},dst=other")] {
            prop_assert!(!image_name(&invalid));
        }
    }
}

#[test]
fn docker_uses_one_local_endpoint_and_mount_for_the_whole_guest_lifetime() {
    let f = Fixture::new();
    let root = f.env.roots().primary();
    let socket = f.state.join("docker.sock");
    let runtime = Runtime::Docker {
        executable: f.temp.path().join("launcher"),
        socket: socket.clone(),
        user: None,
    };
    fs::write(&socket, b"not a socket").expect("file");
    assert!(MountedEnvironment::new(root, runtime.clone(), "alpine:3.20").is_err());
    fs::remove_file(&socket).expect("remove file");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket");
    let env = MountedEnvironment::new(root, runtime, "alpine:3.20").expect("mount");
    let plan = || {
        let spec = CommandSpec::program("cat", ["--", "--mount"])
            .stdin("data")
            .env("ANTHROPIC_API_KEY", "unused")
            .env(verona_types::LOG_PRIVATE_ENV_VAR, "1")
            .env("GREETING", "test");
        command::Commands::new(&env, root, spec).expect("prepare")
    };
    let c = plan();
    assert_ne!(c.name, plan().name);
    let endpoint = format!("unix://{}", socket.canonicalize().expect("path").display());
    let mount = format!("type=bind,src={0},dst={0}", root.display());
    for cmd in [
        &c.create,
        &c.execute,
        &c.remove,
        c.list_guest.as_ref().expect("probe"),
    ] {
        assert!(cmd.env_clear);
        assert!(
            cmd.env
                .iter()
                .all(|(k, _)| k == "PATH" || k == "HOME" || k == "TMPDIR")
        );
        let Invocation::Program { args, .. } = &cmd.invocation else {
            panic!("the command runs a program")
        };
        let words = args
            .iter()
            .map(|a| a.to_str().expect("text"))
            .collect::<Vec<_>>();
        assert_eq!(&words[..3], ["--host", &endpoint, "container"]);
        if words[3] != "ls" {
            assert!(words.contains(&c.name.as_str()));
        }
        match words[3] {
            "create" => {
                let caller = format!(
                    "{}:{}",
                    rustix::process::geteuid().as_raw(),
                    rustix::process::getegid().as_raw()
                );
                assert!(words.windows(2).any(|p| p == ["--user", &caller]));
                assert!(words.contains(&"--cap-drop=ALL"));
                assert!(words.windows(2).any(|p| p == ["--mount", &mount]));
                assert!(words.contains(&"--network=none") && words.contains(&"--pull=never"));
                assert!(words.contains(&"--interactive"));
                assert!(words.ends_with(&[
                    "alpine:3.20",
                    "-u",
                    "ANTHROPIC_API_KEY",
                    "-u",
                    verona_types::LOG_PRIVATE_ENV_VAR,
                    "--",
                    "GREETING=test",
                    "cat",
                    "--",
                    "--mount"
                ]));
            }
            "start" => assert_eq!(&words[4..], ["--attach", "--interactive", &c.name]),
            "rm" => assert_eq!(&words[4..], ["--force", &c.name]),
            "ls" => assert_eq!(
                &words[4..],
                ["--all", "--quiet", "--filter", &format!("name={}", c.name)]
            ),
            _ => panic!("unexpected command"),
        }
    }
}

#[test]
fn mapped_docker_users_come_from_host_configuration() {
    let f = Fixture::new();
    let root = f.env.roots().primary();
    let socket = f.state.join("docker.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket");
    let runtime = Runtime::Docker {
        executable: f.temp.path().join("launcher"),
        socket,
        user: Some((1234, 4321)),
    };
    let env = MountedEnvironment::new(root, runtime, "alpine:3.20").expect("mount");
    let spec = CommandSpec::shell("true")
        .env("UID", "123")
        .env("GID", "321");
    let commands = command::Commands::new(&env, root, spec).expect("prepare");
    let Invocation::Program { args, .. } = commands.create.invocation else {
        panic!("the command runs a program")
    };
    assert!(
        args.windows(2)
            .any(|p| p[0] == "--user" && p[1] == "1234:4321")
    );
}

#[tokio::test]
async fn temporary_removal_failure_retries_only_the_same_guest() {
    let f = Fixture::new();
    f.mark("transient");
    assert!(f.run().await.expect("second attempt").success());
    assert!(f.state.join("removed").exists());
    let attempts = fs::read_to_string(f.state.join("attempts")).expect("log");
    let names = attempts.lines().collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    assert!(names[0].starts_with("verona-"));
    assert_eq!(names[0], names[1]);
}

#[tokio::test]
async fn a_lost_docker_removal_reply_requires_independent_confirmation() {
    let f = Fixture::new();
    let socket = f.state.join("docker.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket");
    let executable = f.temp.path().join("launcher");
    write_executable(
        &executable,
        r#"#!/bin/sh
set -eu
cd "$(dirname "${2#unix://}")"
case "$4" in
    create|start) exit 0 ;;
    rm) exit 1 ;;
    ls)
        if [ -e offline ]; then exit 42; fi
        if [ -e present ]; then echo abc123; fi
        if [ -e warning ]; then echo warning >&2; fi ;;
    *) exit 17 ;;
esac
"#,
    )
    .expect("launcher");
    let env = MountedEnvironment::new(
        f.env.roots().primary(),
        Runtime::Docker {
            executable,
            socket,
            user: None,
        },
        "alpine:3.20",
    )
    .expect("mount");
    let run = || env.run(CommandSpec::shell("true"), never_cancel());
    for marker in ["present", "offline", "warning"] {
        f.mark(marker);
        let err = run().await.expect_err("guest removal unconfirmed");
        assert!(ErrorChain::new(&err).to_string().contains("verona-"));
        fs::remove_file(f.state.join(marker)).expect("clear marker");
    }
    assert!(run().await.expect("confirmed missing").success());
}
