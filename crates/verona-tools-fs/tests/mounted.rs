//! Drive the file and shell tools through both #189 backends using real guests.
#![cfg(unix)]
#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the opt-in guest tests read their worker paths and Docker image from the environment, and check_cancellation awaits its task"
)]

use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde_json::{Value, json};
use verona_exec::{
    env::{Environment, EnvironmentKind, never_cancel},
    mounted::{MountedEnvironment, Runtime},
    output::CapturedStreams,
    process::{CommandSpec, Outcome, ProcessExit},
    shell_tool::ShellTool,
};
use verona_tools::{
    context::{EnvironmentHandle, ToolContext, test_operation_id},
    tool::Tool,
};
use verona_tools_fs::{
    edit::EditTool, glob::GlobTool, grep::GrepTool, list::ListTool, read::ReadTool,
    state::FileStateTracker, write::WriteTool,
};

fn path(variable: &str) -> PathBuf {
    std::env::var_os(variable)
        .unwrap_or_else(|| panic!("set {variable}"))
        .into()
}

#[tokio::test]
#[ignore = "requires a local Docker socket and the preloaded Alpine test image"]
async fn docker() {
    exercise(
        Runtime::Docker {
            executable: path("VERONA_TEST_DOCKER"),
            socket: path("VERONA_TEST_DOCKER_SOCKET"),
            user: None,
        },
        EnvironmentKind::Container,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires msb and a local home with the preloaded Alpine test image"]
async fn microsandbox() {
    exercise(
        Runtime::Microsandbox {
            executable: path("VERONA_TEST_MSB"),
            home: path("VERONA_TEST_MSB_HOME"),
        },
        EnvironmentKind::MicroVm,
    )
    .await;
}

async fn call(tool: &dyn Tool, context: &ToolContext, args: Value) -> String {
    let result = tool.call(context, args).await.expect("tool call");
    assert!(
        !result.is_error,
        "{}: {}",
        tool.name(),
        result.joined_text()
    );
    result.joined_text()
}

async fn exercise(runtime: Runtime, kind: EnvironmentKind) {
    let workspace = tempfile::tempdir().expect("temporary parent");
    let root = workspace.path().join("shared space");
    std::fs::create_dir(&root).expect("workspace");
    let env: Arc<dyn Environment> = Arc::new(
        MountedEnvironment::new(
            root,
            runtime,
            if kind == EnvironmentKind::Container {
                std::env::var("VERONA_TEST_DOCKER_IMAGE").unwrap_or_else(|_| "alpine:3.20".into())
            } else {
                "alpine:3.20".into()
            },
        )
        .expect("create mounted environment"),
    );
    assert_eq!(env.kind(), kind);
    let ctx = ToolContext::new(test_operation_id(1))
        .with_environment(EnvironmentHandle::new(Arc::clone(&env)));
    let records = Arc::new(FileStateTracker::new());
    let read = ReadTool::new(Arc::clone(&records));
    let file = "nested/message.txt";

    call(
        &WriteTool::new(Arc::clone(&records)),
        &ctx,
        json!({"path":file,"content":"before\n"}),
    )
    .await;
    assert!(
        call(&read, &ctx, json!({"path":file}))
            .await
            .contains("before")
    );
    call(
        &EditTool::new(records),
        &ctx,
        json!({
            "path": file, "old_string": "before", "new_string": "edited"
        }),
    )
    .await;
    let shown = call(&ShellTool::new(), &ctx, json!({
        "cwd":"nested", "command":"cat message.txt && echo guest >> message.txt && echo created > created.txt && touch /tmp/local-only"
    })).await;
    assert!(shown.contains("edited"), "{shown}");
    if kind == EnvironmentKind::Container {
        // A rootful Linux daemon with dropped capabilities cannot bypass
        // ordinary directory and file permissions for a non-root caller.
        let root = env.roots().primary();
        let host = root.join(file).metadata().expect("host file");
        let guest = root
            .join("nested/created.txt")
            .metadata()
            .expect("guest file");
        assert_eq!((guest.uid(), guest.gid()), (host.uid(), host.gid()));
    }
    assert_eq!(
        env.read(Path::new(file)).await.expect("read guest write"),
        b"edited\nguest\n"
    );
    assert!(
        call(&read, &ctx, json!({"path":file}))
            .await
            .contains("guest")
    );
    let searches: [(&dyn Tool, Value); 3] = [
        (&ListTool::new(), json!({"path":"nested"})),
        (&GlobTool::new(), json!({"pattern":"**/*.txt"})),
        (&GrepTool::new(), json!({"pattern":"guest"})),
    ];
    for (tool, args) in searches {
        let result = call(tool, &ctx, args).await;
        assert!(result.contains("message.txt"), "{}: {result}", tool.name());
    }
    check_command(env.as_ref()).await;
    check_cancellation(env).await;
}

async fn check_command(env: &dyn Environment) {
    let output = env
        .run(
            CommandSpec::program(
                "/bin/sh",
                [
                    "-c",
                    r#"test ! -e /tmp/local-only && test -z "$SUBQUADRATIC_API_TOKEN" || exit 9
printf '%s\n' "$GREETING" "$1"
cat
echo separate >&2
exit 17"#,
                    "fixture",
                    "$(false)",
                ],
            )
            .env_clear()
            .env("GREETING", "one two")
            .env("SUBQUADRATIC_API_TOKEN", "fixture-only")
            .stdin(b"stdin".to_vec()),
            never_cancel(),
        )
        .await
        .expect("program invocation");
    assert_eq!(output.outcome, Outcome::Completed);
    assert_eq!(output.exit, ProcessExit::Code(17), "{output:?}");
    let CapturedStreams::Separate { stdout, stderr } = output.output else {
        panic!("merged streams")
    };
    assert_eq!(stdout.to_bytes(), b"one two\n$(false)\nstdin");
    assert_eq!(stderr.to_bytes(), b"separate\n");
}

async fn check_cancellation(env: Arc<dyn Environment>) {
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let guest = Arc::clone(&env);
    let running = tokio::spawn(async move {
        let command = CommandSpec::shell("(while [ ! -f release ]; do sleep 0.05; done; echo late > leaked) & touch started; wait")
            .timeout(Duration::from_secs(90));
        guest
            .run(
                command,
                Box::pin(async {
                    stopped.await.expect("stop requested");
                }),
            )
            .await
            .expect("cancel guest")
    });
    tokio::time::timeout(Duration::from_secs(60), async {
        while !env
            .exists(Path::new("started"))
            .await
            .expect("check start barrier")
        {
            assert!(
                !running.is_finished(),
                "command exited before reaching the barrier"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("command reached start barrier");
    stop.send(()).expect("signal cancellation");
    assert_eq!(
        running.await.expect("join command").outcome,
        Outcome::Cancelled
    );
    env.write_atomic(Path::new("release"), b"")
        .await
        .expect("release descendant");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !env.exists(Path::new("leaked"))
            .await
            .expect("check descendant marker")
    );
}
