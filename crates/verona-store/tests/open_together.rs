//! Processes that open one new project at the same moment all succeed
//! (#1346).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test starts its own binary as the other processes, tells them through the environment what to open, and stops them if they wait for one that has died"
)]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use verona_model::id::SessionId;
use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
use verona_types::error::ErrorChain;

const ROOT: &str = "VERONA_TEST_OPEN_TOGETHER";
const PROCESSES: usize = 4;
const ROUNDS: usize = 50;

/// Returns once every process has called this with the same `place`, in all of
/// them at nearly the same moment.
fn meet(place: &Path) {
    fs::create_dir_all(place).unwrap();
    fs::write(place.join(std::process::id().to_string()), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while fs::read_dir(place).unwrap().count() < PROCESSES {
        assert!(Instant::now() < deadline, "another process has stopped");
        thread::yield_now();
    }
}

/// Runs only in the processes that [`processes_open_a_new_project_together`]
/// starts. In each round they open a new project, and then one new session in
/// it.
#[test]
fn open_new_projects_with_the_others() {
    let Some(root) = env::var_os(ROOT).map(PathBuf::from) else {
        return;
    };
    let session: SessionId = "ses_00000000000000000000000000000001".parse().unwrap();
    let mut errors = Vec::new();
    for round in 0..ROUNDS {
        let path = |name| root.join(format!("{round}-{name}"));
        meet(&path("open-the-project"));
        let store = ProjectStore::open(path("project"), Arc::new(ModelIndexer));
        meet(&path("open-the-session"));
        match store.map(|store| store.session(&session)) {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => errors.push(ErrorChain::new(&error).to_string()),
            Err(error) => errors.push(ErrorChain::new(&error).to_string()),
        }
    }
    assert!(
        errors.is_empty(),
        "{} of {ROUNDS} rounds failed: {errors:#?}",
        errors.len()
    );
}

#[test]
fn processes_open_a_new_project_together() {
    let root = tempfile::tempdir().unwrap();
    let start = |_| {
        Command::new(env::current_exe().unwrap())
            .args(["--exact", "open_new_projects_with_the_others"])
            .env(ROOT, root.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let processes: Vec<_> = (0..PROCESSES).map(start).collect();
    for process in processes {
        let output = process.wait_with_output().unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{printed}");
        assert!(printed.contains("1 passed"), "{printed}");
    }
}
