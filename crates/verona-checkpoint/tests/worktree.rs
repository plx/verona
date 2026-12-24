//! Parallel session workspaces with disposable Git repositories (#216).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests build fixture repositories with the git command, which needs the parent's PATH"
)]

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
};

use tempfile::{TempDir, tempdir};
use verona_checkpoint::git::InspectError;
use verona_checkpoint::worktree::{WorktreeError, create_session, remove};
use verona_model::{
    control::{ConfigApplied, ConfigLayer},
    id::{IdGen, ObjectRef, Seq, SessionId, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
    state::SessionState,
};
use verona_store::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    sessions::{SessionError, SessionStart},
};
use verona_types::error::ErrorChain;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").expect("Git executable path"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("absent-config"))
        .args(args)
        .output()
        .expect("run fixture Git");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 fixture Git output")
        .trim()
        .to_owned()
}

struct Fixture {
    _tmp: TempDir,
    checkout: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempdir().expect("temporary project");
        let checkout = tmp.path().join("source checkout");
        let data = tmp.path().join("project data");
        fs::create_dir(&checkout).expect("checkout directory");
        git(&checkout, &["init", "--template=", "--quiet"]);
        fs::write(checkout.join("shared"), "committed").expect("shared file");
        fs::write(checkout.join(".gitignore"), "ignored\n").expect("fixture ignore rules");
        git(&checkout, &["add", "."]);
        git(&checkout, &["commit", "-m", "base"]);
        Self {
            _tmp: tmp,
            checkout,
            data,
        }
    }

    fn open(&self) -> ProjectStore {
        ProjectStore::open(self.data.clone(), Arc::new(ModelIndexer)).expect("open project")
    }

    fn start(&self) -> SessionStart {
        SessionStart {
            project: SessionProjectAssigned {
                project_id: "fixture".into(),
                basis: ProjectBasis::Declared,
                source: None,
                working_directory: Some(
                    self.checkout
                        .to_str()
                        .expect("UTF-8 fixture path")
                        .to_owned(),
                ),
            },
            config: Vec::new(),
            title: Some("Independent edit".into()),
        }
    }

    fn create(&self, store: &ProjectStore, id: SessionId) -> PathBuf {
        let state = create_session(store, &self.checkout, id, self.start())
            .expect("create worktree session");
        assert_eq!(state.session.project_id(), Some("fixture"));
        assert_eq!(state.session.title.as_deref(), Some("Independent edit"));
        path(&state)
    }

    fn worktrees(&self) -> String {
        git(&self.checkout, &["worktree", "list", "--porcelain"])
    }
}

fn path(state: &SessionState) -> PathBuf {
    PathBuf::from(
        state
            .session
            .working_directory()
            .expect("recorded session root"),
    )
}

#[test]
fn two_sessions_edit_the_same_file_without_touching_the_original_index_or_workspace() {
    let f = Fixture::new();
    let original = f.checkout.join("shared");
    fs::write(&original, "staged").unwrap();
    git(&f.checkout, &["add", "shared"]);
    fs::write(&original, "unstaged").unwrap();
    let index = fs::read(f.checkout.join(".git/index")).unwrap();
    let worktrees = f.worktrees();
    let a = SystemIdGen.next_id();
    let b = SystemIdGen.next_id();
    let (left, right) = {
        let store = f.open();
        let left = f.create(&store, a);
        let right = f.create(&store, b);
        assert_ne!(left, right);
        for root in [&left, &right] {
            assert!(root.is_absolute());
            assert_eq!(
                fs::read_to_string(root.join("shared")).unwrap(),
                "committed"
            );
            assert_eq!(git(root, &["branch", "--show-current"]), "");
        }
        thread::scope(|scope| {
            scope.spawn(|| fs::write(left.join("shared"), "left").unwrap());
            scope.spawn(|| fs::write(right.join("shared"), "right").unwrap());
        });
        (left, right)
    };
    let reopened = f.open();
    for (id, root, value) in [(a, &left, "left"), (b, &right, "right")] {
        let state = reopened.load_session(id).unwrap();
        assert_eq!(path(&state), *root);
        assert_eq!(
            fs::read_to_string(path(&state).join("shared")).unwrap(),
            value
        );
        assert!(remove(&reopened, id).is_err());
    }
    fs::write(left.join("shared"), "committed").unwrap();
    remove(&reopened, a).unwrap();
    assert!(!left.exists());
    assert_eq!(path(&reopened.load_session(a).unwrap()), left);
    assert_eq!(fs::read_to_string(right.join("shared")).unwrap(), "right");
    fs::write(right.join("shared"), "committed").unwrap();
    remove(&reopened, b).unwrap();
    assert_eq!(f.worktrees(), worktrees);
    assert_eq!(fs::read_to_string(original).unwrap(), "unstaged");
    assert_eq!(fs::read(f.checkout.join(".git/index")).unwrap(), index);
}

#[test]
fn arbitrary_edits_stay_in_the_selected_checkout_even_when_created_from_a_linked_checkout() {
    use proptest::{
        collection::vec,
        prelude::{any, prop_assert_eq},
        test_runner::{Config, TestRunner},
    };

    let f = Fixture::new();
    let store = f.open();
    let a: SessionId = SystemIdGen.next_id();
    let b: SessionId = SystemIdGen.next_id();
    let first = f.create(&store, a);
    let second = path(&create_session(&store, &first, b, f.start()).unwrap());
    let files = [first.join("shared"), second.join("shared")];
    let initial = b"committed";
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        ..Config::default()
    });
    let edits = vec((0_usize..2, vec(any::<u8>(), 0..32)), 1..16);
    runner
        .run(&edits, |changes| {
            let mut expected = [initial.to_vec(), initial.to_vec()];
            for file in &files {
                fs::write(file, initial).unwrap();
            }
            for (i, data) in changes {
                fs::write(&files[i], &data).unwrap();
                expected[i] = data;
                for (file, bytes) in files.iter().zip(&expected) {
                    prop_assert_eq!(&fs::read(file).unwrap(), bytes);
                }
            }
            prop_assert_eq!(fs::read(f.checkout.join("shared")).unwrap(), initial);
            Ok(())
        })
        .unwrap();
    for file in &files {
        fs::write(file, initial).unwrap();
    }
    remove(&store, a).unwrap();
    remove(&store, b).unwrap();
}

#[test]
fn removal_requires_an_idle_checkout_with_no_unpreserved_work() {
    let f = Fixture::new();
    let store = f.open();
    let id = SystemIdGen.next_id();
    let root = f.create(&store, id);
    let lease = store.reserve_session(id).unwrap();
    assert!(matches!(
        remove(&f.open(), id),
        Err(WorktreeError::Session(SessionError::ActiveWriter(busy))) if busy == id
    ));
    drop(lease);
    for file in ["untracked", "ignored"] {
        let path = root.join(file);
        fs::write(&path, "keep").unwrap();
        assert!(matches!(remove(&store, id), Err(WorktreeError::Changed)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
        fs::remove_file(path).unwrap();
    }
    git(&root, &["update-index", "--assume-unchanged", "shared"]);
    fs::write(root.join("shared"), "changed").unwrap();
    assert!(matches!(
        remove(&store, id),
        Err(WorktreeError::UncheckedEntries)
    ));
    git(&root, &["update-index", "--no-assume-unchanged", "shared"]);
    git(&root, &["add", "shared"]);
    assert!(matches!(remove(&store, id), Err(WorktreeError::Changed)));
    git(&root, &["commit", "-m", "keep this detached commit"]);
    assert!(matches!(
        remove(&store, id),
        Err(WorktreeError::HeadChanged)
    ));
    assert_eq!(fs::read_to_string(root.join("shared")).unwrap(), "changed");
}

#[test]
fn active_writer_prevents_allocation_before_any_checkout_is_created() {
    let f = Fixture::new();
    let store = f.open();
    let id = SystemIdGen.next_id();
    let before = f.worktrees();
    let lease = store.reserve_session(id).unwrap();
    assert!(create_session(&f.open(), &f.checkout, id, f.start()).is_err());
    assert_eq!(f.worktrees(), before);
    drop(lease);
    f.create(&store, id);
    remove(&store, id).unwrap();
}

#[test]
fn failed_journal_creation_rolls_back_and_duplicate_session_keeps_its_checkout() {
    let f = Fixture::new();
    let store = f.open();
    let id = SystemIdGen.next_id();
    let worktrees = f.worktrees();
    let mut start = f.start();
    start.config.push(ConfigApplied {
        layer: ConfigLayer::Project,
        values_ref: ObjectRef::of(b"absent"),
        source: None,
    });
    assert!(matches!(
        create_session(&store, &f.checkout, id, start),
        Err(WorktreeError::Session(SessionError::Object(_)))
    ));
    assert_eq!(store.head(&id).unwrap(), Seq::ZERO);
    assert_eq!(f.worktrees(), worktrees);
    let root = f.create(&store, id);
    assert!(matches!(
        create_session(&store, &f.checkout, id, f.start()),
        Err(WorktreeError::SessionExists)
    ));
    assert_eq!(path(&store.load_session(id).unwrap()), root);
    remove(&store, id).unwrap();
}

/// If the journal cannot be read after a failed creation, the session may
/// exist. Both failures are reported and the checkout stays (#791).
#[test]
fn a_journal_that_cannot_be_read_after_a_failed_creation_keeps_both_errors() {
    let f = Fixture::new();
    let store = f.open();
    let id = SystemIdGen.next_id();
    // Git runs this filter while it fills the new checkout, after the session's
    // journal was seen to be empty and before the session is created.
    git(
        &f.checkout,
        &[
            "config",
            "filter.damage.smudge",
            &format!(
                "cat && echo damaged > '{}'",
                store.session_path(&id).display()
            ),
        ],
    );
    let info = f.checkout.join(".git/info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), "shared filter=damage\n").unwrap();
    let mut start = f.start();
    start.config.push(ConfigApplied {
        layer: ConfigLayer::Project,
        values_ref: ObjectRef::of(b"absent"),
        source: None,
    });
    let error = create_session(&store, &f.checkout, id, start).unwrap_err();
    let WorktreeError::Uncertain { creation, source } = &error else {
        panic!("{error:?}");
    };
    assert!(matches!(creation, SessionError::Object(_)), "{creation:?}");
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        format!(
            "session creation failed ({}), cannot tell whether the session exists, \
             worktree retained: {}",
            ErrorChain::new(creation),
            ErrorChain::new(source)
        )
    );
    let root = f.data.join("session-worktrees").join(id.to_string());
    assert_eq!(
        fs::read_to_string(root.join("shared")).unwrap(),
        "committed"
    );
}

#[test]
fn unmanaged_or_replaced_checkouts_are_never_removed() {
    let f = Fixture::new();
    let store = f.open();
    let ordinary = SystemIdGen.next_id();
    store.create_session(ordinary, f.start()).unwrap();
    assert!(matches!(
        remove(&store, ordinary),
        Err(WorktreeError::NotManaged)
    ));
    let id = SystemIdGen.next_id();
    let root = f.create(&store, id);
    let path = root.to_str().unwrap();
    git(&f.checkout, &["worktree", "remove", path]);
    git(&f.checkout, &["worktree", "add", "--detach", path, "HEAD"]);
    assert!(matches!(
        remove(&store, id),
        Err(WorktreeError::MissingRecord(_))
    ));
    assert!(root.join("shared").is_file());
}

/// Markers from before #783 have the same bytes. One whose commit is not a Git
/// object id cannot be read, and the checkout stays.
#[test]
fn a_marker_keeps_its_stored_bytes_and_must_name_a_commit() {
    let f = Fixture::new();
    let store = f.open();
    let id = SystemIdGen.next_id();
    let root = f.create(&store, id);
    let base = git(&f.checkout, &["rev-parse", "HEAD"]);
    let marker = f
        .checkout
        .join(".git/worktrees")
        .join(id.to_string())
        .join("verona-session.json");
    let stored = fs::read_to_string(&marker).unwrap();
    let recorded = serde_json::to_string(&root).unwrap();
    assert_eq!(
        stored,
        format!(r#"{{"id":"{id}","root":{recorded},"base":"{base}"}}"#)
    );

    fs::write(&marker, stored.replace(&base, "main")).unwrap();
    let error = remove(&store, id).unwrap_err();
    assert!(matches!(error, WorktreeError::Record(_)), "{error:?}");
    assert!(root.join("shared").is_file());

    fs::write(&marker, stored).unwrap();
    remove(&store, id).unwrap();
    assert!(!root.exists());
}

#[test]
fn unborn_and_occupied_destinations_never_record_a_session() {
    let f = Fixture::new();
    let store = f.open();
    let id = SystemIdGen.next_id();
    let unborn = f.data.join("unborn");
    fs::create_dir(&unborn).unwrap();
    git(&unborn, &["init", "--template=", "--quiet"]);
    assert!(matches!(
        create_session(&store, &unborn, id, f.start()),
        Err(WorktreeError::Inspect(InspectError::Head(_)))
    ));
    let occupied = f.data.join("session-worktrees").join(id.to_string());
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join("note"), "keep").unwrap();
    assert!(matches!(
        create_session(&store, &f.checkout, id, f.start()),
        Err(WorktreeError::Reserve(cause)) if cause.kind() == io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read_to_string(occupied.join("note")).unwrap(), "keep");
    assert_eq!(store.head(&id).unwrap(), Seq::ZERO);
}
