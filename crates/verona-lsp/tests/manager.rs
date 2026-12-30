//! End-to-end language detection, per-root isolation and crash recovery (#182).

#![cfg(test)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::Probe;
use proptest::prelude::*;
use serde_json::{Value, json};
use verona_config::load::{Config, Loader};
use verona_lsp::client::ClientOptions;
use verona_lsp::diagnostics::Mode;
use verona_lsp::manager::{Manager, ManagerError};
use verona_lsp::registry::{Definition, Registry, RegistryError};
use verona_permissions::paths::PathViolation;
use verona_testkit::checkout::{config_root, python};

/// A temporary workspace, removed on drop. Its root is resolved, so it
/// matches the resolved paths the manager records.
struct Workspace {
    root: PathBuf,
    _dir: tempfile::TempDir,
}
impl Workspace {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create workspace");
        let root = dir.path().canonicalize().expect("resolve workspace path");
        Self { root, _dir: dir }
    }
}

fn definition() -> Definition {
    serde_json::from_value(json!({
        "command":python(), "args":[verona_testkit::package_path!("tests/server.py")],
        "languages":{"plaintext":["txt"],"other":["alt"]}
    }))
    .expect("decode fixture server definition")
}
/// The test process's `PATH`, which the host would pass to the registry.
#[expect(
    clippy::disallowed_methods,
    reason = "the test passes its own PATH to the registry, as the host passes its snapshot's"
)]
fn host_path() -> Vec<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect()
}
fn registry(def: Definition) -> Registry {
    Registry::new([("test".into(), def)].into())
        .expect("index fixture languages")
        .with_search_path(host_path())
}
async fn probe(manager: &mut Manager, path: &Path, argument: &str) -> Value {
    manager
        .client(path)
        .await
        .expect("start fixture server")
        .request::<Probe>(json!(argument))
        .await
        .expect("read fixture state")
}

#[tokio::test]
async fn crashed_server_reopens_only_live_buffers_with_their_latest_text_and_root() {
    let space = Workspace::new();
    let root = &space.root;
    let nested = root.join("nested workspace");
    fs::create_dir(&nested).unwrap();
    let mut manager = Manager::new(registry(definition()), [root.to_owned(), nested.clone()])
        .unwrap()
        .with_timeout(Duration::from_secs(4));
    let outside = root.join("outer.txt");
    let file = nested.join("notes #1.txt");
    let other = nested.join("more.alt");
    let closed = nested.join("closed.txt");
    manager.open(&outside, "other root".into()).await.unwrap();
    manager.open(&file, "disk version".into()).await.unwrap();
    manager.replace(&file, "unsaved 🦀".into()).await.unwrap();
    manager
        .open(&other, "second language".into())
        .await
        .unwrap();
    manager.open(&closed, "close me".into()).await.unwrap();
    manager.close(&closed).unwrap();
    let before = probe(&mut manager, &file, "snapshot").await;
    assert_eq!(
        before["responses"]["folders"]["result"][0]["name"],
        "nested workspace"
    );
    let failure = manager
        .client(&file)
        .await
        .unwrap()
        .request::<Probe>(json!("disconnect"))
        .await;
    assert!(failure.is_err());
    let after = probe(&mut manager, &file, "snapshot").await;
    let opens: Vec<_> = after["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e[0] == "textDocument/didOpen")
        .map(|e| &e[1])
        .collect();
    assert_eq!(opens.len(), 2);
    assert!(
        opens.iter().any(|d| d["text"] == "unsaved 🦀"
            && d["uri"].as_str().unwrap().ends_with("/notes%20%231.txt"))
    );
    assert!(
        opens
            .iter()
            .any(|d| d["languageId"] == "other" && d["text"] == "second language")
    );
    let outer = probe(&mut manager, &outside, "snapshot").await;
    assert_eq!(
        outer["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e[0] == "textDocument/didOpen")
            .count(),
        1
    );
    manager.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn missing_binary_uses_an_installer_only_when_the_host_opts_in() {
    let space = Workspace::new();
    let executable = space.root.join("local-stdio-peer");
    let input = space.root.join("text.txt");
    let mut def = definition();
    def.command = executable.clone();
    def.install = vec![
        python(),
        "-c".into(),
        "import os,sys; os.symlink(sys.executable,sys.argv[1])".into(),
        executable.to_str().unwrap().into(),
    ];
    let mut manager = Manager::new(registry(def), [space.root.clone()]).unwrap();
    assert!(matches!(
        manager.client(&input).await,
        Err(ManagerError::Registry(RegistryError::Missing(_)))
    ));
    assert!(!executable.exists());
    let mut manager = manager.with_installation(true);
    manager.open(&input, "installed".into()).await.unwrap();
    assert!(executable.exists());
    manager.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_that_cannot_be_resolved_is_not_reported_as_unmanaged() {
    let space = Workspace::new();
    let mut manager = Manager::new(registry(definition()), [space.root.clone()]).unwrap();
    let looped = space.root.join("loop.txt");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    let error = manager.open(&looped, "text".into()).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ManagerError::Path(PathViolation::SymlinkLoop { path }) if *path == looped
        ),
        "{error:?}"
    );
    fs::write(space.root.join("file"), "").unwrap();
    let below = space.root.join("file/text.txt");
    let error = manager.open(&below, "text".into()).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ManagerError::Path(PathViolation::Unresolvable { path, .. }) if *path == below
        ),
        "{error:?}"
    );
    for path in [&looped, &below] {
        let handled = manager.handles(path);
        assert!(
            matches!(&handled, Err(ManagerError::Path(_))),
            "{handled:?}"
        );
    }
    // A path that resolves can still have no server.
    let other = space.root.join("text.unknown");
    let error = manager.open(&other, "text".into()).await.unwrap_err();
    assert!(
        matches!(&error, ManagerError::Unmanaged(path) if *path == other),
        "{error:?}"
    );
}

#[test]
fn only_a_file_outside_the_roots_or_without_a_language_is_not_handled() {
    let space = Workspace::new();
    let manager = Manager::new(registry(definition()), [space.root.clone()]).unwrap();
    let outside = space.root.parent().unwrap().join("text.txt");
    for (path, expected) in [
        (space.root.join("text.txt"), true),
        (space.root.join("text.unknown"), false),
        (outside, false),
    ] {
        assert_eq!(manager.handles(&path).unwrap(), expected, "{path:?}");
    }
}

/// `Url` leaves `[`, `]` and `|` in a path, where a URI may not hold them (#1433).
#[tokio::test]
async fn a_server_learns_of_a_root_and_a_file_with_brackets_or_a_bar_and_reopens_the_file() {
    let space = Workspace::new();
    let root = space.root.join("[w]|x");
    fs::create_dir(&root).unwrap();
    let file = root.join("[id]|x.txt");
    let mut manager = Manager::new(registry(definition()), [root]).unwrap();
    assert!(manager.handles(&file).unwrap());
    manager.open(&file, "first".into()).await.unwrap();
    manager.replace(&file, "second".into()).await.unwrap();
    let failure = manager.client(&file).await.unwrap();
    let failure = failure.request::<Probe>(json!("disconnect")).await;
    assert!(failure.is_err());
    let after = probe(&mut manager, &file, "snapshot").await;
    let folder = &after["responses"]["folders"]["result"][0]["uri"];
    assert!(
        folder.as_str().unwrap().ends_with("/%5Bw%5D%7Cx"),
        "{after}"
    );
    let events = after["events"].as_array().unwrap();
    let opened = events.iter().find(|e| e[0] == "textDocument/didOpen");
    let opened = &opened.expect("the file is open again")[1];
    let uri = opened["uri"].as_str().unwrap();
    assert!(uri.ends_with("/%5Bw%5D%7Cx/%5Bid%5D%7Cx.txt"), "{uri}");
    assert_eq!(opened["text"], "second");
    manager.close(&file).unwrap();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_program_named_without_a_path_is_found_only_on_the_search_path_the_host_supplies() {
    let space = Workspace::new();
    let input = space.root.join("text.txt");
    // The server is a shell, because `python` can be an absolute path, which
    // needs no search.
    let def = Definition {
        command: "sh".into(),
        args: vec![
            "-c".into(),
            r#"exec "$0" "$1""#.into(),
            python(),
            verona_testkit::package_path!("tests/server.py"),
        ],
        ..definition()
    };
    let unsearched = Registry::new([("test".into(), def.clone())].into()).unwrap();
    let mut manager = Manager::new(unsearched, [space.root.clone()]).unwrap();
    assert!(matches!(
        manager.client(&input).await,
        Err(ManagerError::Registry(RegistryError::Missing(program))) if program == Path::new("sh")
    ));
    let mut manager = Manager::new(registry(def), [space.root.clone()])
        .unwrap()
        .with_timeout(Duration::from_secs(4));
    manager.open(&input, "found".into()).await.unwrap();
    manager.shutdown().await.unwrap();
}

/// Wait for a background job to write its process ID to `path`.
#[cfg(unix)]
async fn wait_for_pid(path: &Path) {
    let read = async {
        loop {
            if let Ok(pid) = fs::read_to_string(path)
                && pid.trim().parse::<u32>().is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("the background job should start");
}

/// Check that a background job that would create `marker` within two seconds
/// did not survive.
#[cfg(unix)]
async fn assert_no_survivor(marker: &Path) {
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !marker.exists(),
        "a background job outlived its parent and wrote {}",
        marker.display()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_manager_kills_the_servers_process_tree() {
    let space = Workspace::new();
    // `exec` replaces the shell, so the background job becomes a child of the
    // server. It runs in the root, the server's working directory, and waits
    // for `stopped`, however long the server takes to start.
    let def: Definition = serde_json::from_value(json!({
        "command": "/bin/sh",
        "args": [
            "-c",
            r#"(for _ in $(seq 600); do [ -e stopped ] && touch survived && break; sleep 0.05; done) </dev/null >/dev/null 2>&1 & echo $! > grandchild; exec "$1" "$0""#,
            verona_testkit::package_path!("tests/server.py"),
            python(),
        ],
        "languages": {"plaintext": ["txt"]}
    }))
    .expect("decode the server definition");
    let mut manager = Manager::new(registry(def), [space.root.clone()])
        .unwrap()
        .with_timeout(Duration::from_secs(4));
    manager
        .open(&space.root.join("notes.txt"), "text".into())
        .await
        .unwrap();
    wait_for_pid(&space.root.join("grandchild")).await;
    drop(manager);
    fs::write(space.root.join("stopped"), "").unwrap();
    assert_no_survivor(&space.root.join("survived")).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_installer_leaves_no_process_behind() {
    let space = Workspace::new();
    let marker = space.root.join("survived");
    let pid = space.root.join("grandchild");
    let mut def = definition();
    def.command = space.root.join("never-installed");
    // The installer runs in the system temporary directory, so its paths are
    // absolute.
    def.install = vec![
        "/bin/sh".into(),
        "-c".into(),
        r#"(sleep 2; touch "$0") </dev/null >/dev/null 2>&1 & echo $! > "$1"; sleep 30"#.into(),
        marker.to_str().unwrap().into(),
        pid.to_str().unwrap().into(),
    ];
    let mut manager = Manager::new(registry(def), [space.root.clone()])
        .unwrap()
        .with_installation(true)
        .with_timeout(Duration::from_secs(1));
    let started = tokio::time::Instant::now();
    assert!(matches!(
        manager.client(&space.root.join("text.txt")).await,
        Err(ManagerError::Install(installer)) if installer == "/bin/sh"
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    wait_for_pid(&pid).await;
    assert_no_survivor(&marker).await;
}

#[test]
fn host_config_selects_server_definitions_and_project_commands_cannot_replace_them() {
    let space = Workspace::new();
    let host = space.root.join("host.toml");
    fs::write(
        &host,
        "[lsp.servers.peer]\ncommand='host-peer'\nlanguages={text=['txt']}\n",
    )
    .unwrap();
    fs::create_dir(space.root.join(".verona")).unwrap();
    fs::write(
        space.root.join(".verona/config.toml"),
        "[lsp.servers.peer]\ncommand='./project-peer'\nlanguages={other=['alt']}\n",
    )
    .unwrap();
    let config = Loader::new()
        .user_file(&host)
        .project_root(&config_root(&space.root))
        .load()
        .unwrap();
    let registry = Registry::from_config(&config).unwrap();
    assert_eq!(
        registry.detect(Path::new("greeting.TXT")),
        Some(("peer", "text"))
    );
    assert_eq!(registry.detect(Path::new("file.alt")), None);
    assert_eq!(
        registry.detect(Path::new("src/main.rs")),
        Some(("rust-analyzer", "rust"))
    );
    let invalid = Loader::new()
        .user_file(&host)
        .flag("lsp.servers.peer.languages.text=['rs']")
        .load()
        .unwrap();
    assert_eq!(
        settings_error(&invalid),
        "command-line overrides (flags layer): key `lsp.servers`: \
         invalid language server definition: rust-analyzer: ambiguous extension rs"
    );
}

/// The error for `[lsp]` settings that `Registry::from_config` rejects.
/// Fails when any form of it shows the marker.
fn settings_error(config: &Config) -> String {
    let error = Registry::from_config(config).expect_err("invalid [lsp] settings");
    let text = error.to_string();
    let debug = format!("{error:?}\n{error:#?}");
    assert!(!format!("{text}\n{debug}").contains("sentinel"), "{debug}");
    text
}

#[test]
fn errors_name_the_setting_and_the_problem_without_the_rejected_value() {
    let list = "invalid value, expected a sequence";
    let modes = "invalid value, expected one of `off`, `auto`, `on_request`";
    // Without its closing brace, a `-c` argument or a variable is one string.
    let unclosed = "{command='peer', settings={token='sentinel'}";
    for (key, value, at_fault, problem) in [
        (
            "lsp.servers.peer",
            "{command='peer', languages={}, args=1, settings={token='sentinel'}}",
            "lsp.servers.peer.args",
            list,
        ),
        (
            "lsp.servers.peer",
            "{command='peer', languages={}, args='--token=sentinel, expected sentinel'}",
            "lsp.servers.peer.args",
            list,
        ),
        (
            "lsp.servers.peer",
            unclosed,
            "lsp.servers.peer",
            "invalid value, expected a table",
        ),
        (
            "lsp.servers.peer",
            "{command='peer', languages={}, options={token='sentinel'}}",
            "lsp.servers.peer.options",
            "unknown field `options`, expected one of `command`, `args`, `languages`, `settings`, `install`",
        ),
        (
            "lsp.servers.peer",
            "{command='peer', settings={token='sentinel'}}",
            "lsp.servers.peer",
            "missing field `languages`",
        ),
        (
            "lsp.diagnostics.mode",
            "'sentinel'",
            "lsp.diagnostics.mode",
            modes,
        ),
        (
            "lsp.diagnostics.mode",
            "['sentinel']",
            "lsp.diagnostics.mode",
            "invalid value, expected string or table",
        ),
        // The parser's "expected table, found string" is not a known form.
        (
            "lsp.diagnostics.mode",
            "{auto='sentinel'}",
            "lsp.diagnostics.mode.auto",
            "invalid value",
        ),
    ] {
        let problem = format!("key `{at_fault}`: {problem}");
        let flag = Loader::new().flag(format!("{key}={value}"));
        assert_eq!(
            settings_error(&flag.load().unwrap()),
            format!("command-line overrides (flags layer): {problem}")
        );

        let name = format!("VERONA_{}", key.replace('.', "__").to_uppercase());
        let variable = Loader::new().env([(name.as_str(), value)]);
        assert_eq!(
            settings_error(&variable.load().unwrap()),
            format!("environment variable {name} (env layer): {problem}")
        );

        // A file with an unclosed brace does not load at all.
        if value != unclosed {
            let space = Workspace::new();
            let file = space.root.join("user.toml");
            fs::write(&file, format!("{key} = {value}\n")).unwrap();
            let error = settings_error(&Loader::new().user_file(&file).load().unwrap());
            assert!(
                error.starts_with(&format!("{}:1:", file.display())),
                "{error}"
            );
            assert!(
                error.ends_with(&format!(" (user layer): {problem}")),
                "{error}"
            );
        }
    }
}

#[test]
fn a_host_setting_that_a_trusted_checkout_replaces_is_still_reported_without_its_value() {
    let space = Workspace::new();
    let host = space.root.join("host.toml");
    fs::write(
        &host,
        "[lsp.servers.peer]\ncommand='peer'\nargs='--token=sentinel'\nlanguages={text=['txt']}\n",
    )
    .unwrap();
    fs::create_dir(space.root.join(".verona")).unwrap();
    fs::write(
        space.root.join(".verona/config.toml"),
        "[lsp.servers.peer]\nargs=[]\n",
    )
    .unwrap();
    let mut config = Loader::new()
        .user_file(&host)
        .project_root(&config_root(&space.root))
        .load()
        .unwrap();
    config.set_workspace_trusted(true);
    assert_eq!(
        settings_error(&config),
        format!(
            "{}:3:1 (user layer): key `lsp.servers.peer.args`: invalid value, expected a sequence",
            host.display()
        )
    );
}

#[test]
fn debug_output_leaves_out_server_settings_and_arguments() {
    fn shown(value: &impl std::fmt::Debug) -> String {
        let text = format!("{value:?}\n{value:#?}");
        assert!(!text.contains("sentinel"), "{text}");
        text
    }

    let def: Definition = serde_json::from_value(json!({
        "command":"env", "args":["TOKEN=sentinel-argument","peer"],
        "languages":{"text":["txt"]}, "settings":{"token":"sentinel-setting"},
        "install":["installer","--token=sentinel-installer"]
    }))
    .unwrap();
    let options = ClientOptions {
        settings: def.settings.clone(),
        ..ClientOptions::default()
    };
    assert_eq!(options.settings["token"], "sentinel-setting");
    shown(&options);
    let text = shown(&def);
    assert!(
        text.contains(r#"command: "env", languages: {"text": ["txt"]}"#),
        "{text}"
    );
    let text = shown(&registry(def));
    assert!(
        text.contains(r#""test": Definition { command: "env""#),
        "{text}"
    );
}

#[tokio::test]
async fn only_a_trusted_checkout_can_start_its_language_server() {
    let space = Workspace::new();
    let project = space.root.join(".verona");
    fs::create_dir(&project).unwrap();
    let script = PathBuf::from(verona_testkit::package_path!("tests/server.py"));
    fs::write(project.join("config.toml"), format!(
        "[lsp]\ntools=true\n[lsp.servers.peer]\ncommand={}\nargs=['{}']\nlanguages={{plaintext=['fixture']}}\n",
        json!(python()),
        script.display(),
    )).unwrap();
    let mut config = Loader::new()
        .project_root(&config_root(&space.root))
        .load()
        .unwrap();
    let path = space.root.join("example.fixture");
    fs::write(&path, "sample").unwrap();
    let untrusted = Registry::from_config(&config).unwrap();
    assert!(!untrusted.tools());
    assert!(untrusted.detect(&path).is_none());
    config.set_workspace_trusted(true);
    assert!(!Registry::from_config(&config).unwrap().tools());
    let registry = Registry::from_config(&config)
        .unwrap()
        .with_search_path(host_path());
    let mut manager = Manager::new(registry, [space.root.clone()]).unwrap();
    manager.open(&path, "sample".into()).await.unwrap();
    let response = probe(&mut manager, &path, "fixture").await;
    assert!(response.is_object(), "{response}");
    manager.shutdown().await.unwrap();
}

#[test]
fn diagnostics_settings_come_from_a_checkout_only_once_it_is_trusted() {
    let space = Workspace::new();
    let host = space.root.join("host.toml");
    fs::write(&host, "[lsp.diagnostics]\nmode='on_request'\nlimit=3\n").unwrap();
    fs::create_dir(space.root.join(".verona")).unwrap();
    fs::write(
        space.root.join(".verona/config.toml"),
        "[lsp.diagnostics]\nmode='auto'\nlimit=7\n",
    )
    .unwrap();
    let mut config = Loader::new()
        .user_file(&host)
        .project_root(&config_root(&space.root))
        .load()
        .unwrap();
    let untrusted = Registry::from_config(&config).unwrap().diagnostics();
    assert_eq!(untrusted.mode, Mode::OnRequest);
    assert_eq!(untrusted.limit.get(), 3);
    config.set_workspace_trusted(true);
    let trusted = Registry::from_config(&config).unwrap().diagnostics();
    assert_eq!(trusted.mode, Mode::Auto);
    assert_eq!(trusted.limit.get(), 7);
}

proptest! {
    #[test]
    fn extension_detection_is_case_insensitive_and_filename_local(
        dirs in prop::collection::vec("[a-z.]{1,12}", 0..4),
        stem in "[a-zA-Z0-9_.]{1,18}", uppercase in prop::array::uniform3(any::<bool>()),
    ) {
        let suffix: String = "txt".chars().zip(uppercase).map(|(c, upper)| if upper { c.to_ascii_uppercase() } else { c }).collect();
        let path = dirs.iter().collect::<PathBuf>().join(format!("{stem}.{suffix}"));
        let registry = registry(definition());
        prop_assert_eq!(registry.detect(&path), Some(("test", "plaintext")));
        prop_assert_eq!(registry.detect(&path.with_extension("unknown")), None);
    }
}

#[tokio::test]
async fn editor_buffers_survive_directory_renames_and_close_even_after_disconnect() {
    let space = Workspace::new();
    let dir = space.root.join("before");
    fs::create_dir(&dir).unwrap();
    let kept = dir.join("kept.txt");
    let closed = dir.join("closed.txt");
    let mut manager = Manager::new(registry(definition()), [space.root.clone()]).unwrap();
    manager.open(&kept, "initial".into()).await.unwrap();
    manager.open(&closed, "discard".into()).await.unwrap();
    fs::rename(&dir, space.root.join("after")).unwrap();
    manager
        .replace(&kept, "editor contents".into())
        .await
        .unwrap();
    assert!(
        manager
            .client(&closed)
            .await
            .unwrap()
            .request::<Probe>(json!("disconnect"))
            .await
            .is_err()
    );
    manager.close(&closed).unwrap();
    let snapshot = probe(&mut manager, &kept, "snapshot").await;
    let opens: Vec<_> = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e[0] == "textDocument/didOpen")
        .collect();
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0][1]["text"], "editor contents");
    manager.close(&kept).unwrap();
    manager.shutdown().await.unwrap();
}
