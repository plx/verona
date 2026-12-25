//! End-to-end tests for personal project settings (#347) against real git
//! worktrees: a value in the personal file applies in the main checkout and
//! every linked worktree, and nowhere else.
//!
//! The tests skip themselves when `git` cannot run.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests build worktree fixtures with the git command"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use toml::Value;
use verona_config::layer::{KeyPath, Layer};
use verona_config::load::{Loader, local_file, project_file};
use verona_config::paths::StorageLayout;
use verona_config::personal::ProjectIdentity;
use verona_types::ConfigRoot;

fn config_root(dir: &Path) -> ConfigRoot {
    ConfigRoot::new(dir.to_owned().try_into().unwrap())
}

/// A fresh directory under Cargo's per-target temporary directory, removed
/// when the `TempDir` drops. Its path is canonical, since the target
/// directory may sit behind a link (macOS `/var` is one), so it matches the
/// paths git reports.
fn scratch() -> TempDir {
    let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("canonical target temporary directory");
    tempfile::tempdir_in(parent).expect("create scratch dir")
}

/// Runs git in `dir`, isolated from the machine's git configuration.
/// Returns `false` when git is not available.
fn git(dir: &Path, args: &[&str]) -> bool {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Verona Tests",
            "-c",
            "user.email=tests@verona.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("no-such-gitconfig"))
        .output();
    match output {
        Ok(output) if output.status.success() => true,
        Ok(output) => panic!(
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(_) => false,
    }
}

/// A repository at `<dir>/repo` with one commit and a linked worktree at
/// `<dir>/repo-feature`. `None` when git is not available.
fn repo_with_worktree(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let main = dir.join("repo");
    fs::create_dir_all(&main).expect("mkdir");
    if !git(&main, &["init", "--quiet"]) {
        eprintln!("skipping: git is not available");
        return None;
    }
    git(
        &main,
        &["commit", "--quiet", "--allow-empty", "-m", "initial"],
    );
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feature",
            "../repo-feature",
        ],
    );
    Some((main, dir.join("repo-feature")))
}

fn key(text: &str) -> KeyPath {
    KeyPath::parse(text).expect("valid key")
}

fn load(layout: &StorageLayout, root: &Path) -> verona_config::load::Config {
    let identity = ProjectIdentity::resolve(root).expect("identity");
    Loader::new()
        .project_root(&config_root(root))
        .personal_file(layout.personal_file(&identity))
        .load()
        .expect("loads")
}

#[test]
fn personal_settings_reach_every_worktree_and_no_other_project() {
    let tmp = scratch();
    let dir = tmp.path();
    let Some((main, worktree)) = repo_with_worktree(dir) else {
        return;
    };
    let layout = StorageLayout::under_home(dir.join("verona-home"));

    let from_worktree = ProjectIdentity::resolve(&worktree).expect("worktree");
    assert!(from_worktree.is_linked_worktree());
    assert_eq!(from_worktree.path(), main);

    // Set up the file from the worktree; the main checkout sees it too.
    let path = layout
        .ensure_personal_file(&from_worktree)
        .expect("create personal file");
    let mut text = fs::read_to_string(&path).expect("read");
    text.push_str("\n[mcp.servers.notes]\ncommand = \"notes-mcp\"\n");
    fs::write(&path, text).expect("write");

    for root in [&main, &worktree] {
        let config = load(&layout, root);
        let server = key("mcp.servers.notes.command");
        assert_eq!(
            config.get(&server),
            Some(&Value::from("notes-mcp")),
            "{}",
            root.display()
        );
        assert_eq!(
            config
                .provenance(&server)
                .map(verona_config::load::Provenance::layer),
            Some(Layer::Personal)
        );
    }

    // Another repository does not.
    let other = dir.join("other");
    fs::create_dir_all(&other).expect("mkdir");
    git(&other, &["init", "--quiet"]);
    assert_eq!(
        load(&layout, &other).get(&key("mcp.servers.notes.command")),
        None
    );
}

#[test]
fn the_shared_project_file_and_the_local_file_bracket_the_personal_one() {
    let tmp = scratch();
    let dir = tmp.path();
    let Some((main, worktree)) = repo_with_worktree(dir) else {
        return;
    };
    let layout = StorageLayout::under_home(dir.join("verona-home"));
    let identity = ProjectIdentity::resolve(&main).expect("identity");
    let path = layout.ensure_personal_file(&identity).expect("create");
    fs::write(
        &path,
        "[permissions]\ndefault_mode = \"personal\"\nmax_turns = 7\n",
    )
    .expect("write");
    for root in [&main, &worktree] {
        fs::create_dir_all(root.join(".verona")).expect("mkdir");
        fs::write(
            project_file(root),
            "[permissions]\ndefault_mode = \"project\"\nmax_turns = 1\n",
        )
        .expect("write");
    }
    // Only the worktree overrides the mode for itself.
    fs::write(
        local_file(&worktree),
        "[permissions]\ndefault_mode = \"local\"\n",
    )
    .expect("write");

    let mode = key("permissions.default_mode");
    let turns = key("permissions.max_turns");
    let in_main = load(&layout, &main);
    assert_eq!(in_main.get(&mode), Some(&Value::from("personal")));
    assert_eq!(in_main.get(&turns), Some(&Value::from(7)));
    let in_worktree = load(&layout, &worktree);
    assert_eq!(in_worktree.get(&mode), Some(&Value::from("local")));
    assert_eq!(in_worktree.get(&turns), Some(&Value::from(7)));
}
