//! Temp-directory tests for instruction discovery and loading (#60).

#![cfg(test)]

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use verona_instructions::{
    Candidate, DiscoverError, FileGate, InstructionFile, InstructionLoad, InstructionLoader,
    InstructionScope, InstructionSnapshot, LoadError, SkippedFile, Truncation, Verdict,
    digest_bytes,
};
use verona_types::ByteSize;

/// A temporary directory removed on drop. Its path is resolved, so it
/// matches the resolved paths the loader records (macOS `/var` is a link).
struct TempRoot {
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl TempRoot {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = fs::canonicalize(dir.path()).expect("resolve temp dir");
        Self { path, _dir: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("create parents");
        fs::write(&path, text).expect("write file");
        path
    }

    fn mkdir(&self, rel: &str) -> PathBuf {
        let path = self.path.join(rel);
        fs::create_dir_all(&path).expect("create dir");
        path
    }
}

fn paths(snapshot: &InstructionSnapshot) -> Vec<PathBuf> {
    snapshot
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect()
}

/// The gate that lets every file through.
fn every_file(_: &Candidate) -> Verdict {
    Verdict::Load
}

/// The files at the start, without the rest of the record.
trait Load {
    fn load(&self) -> Result<InstructionSnapshot, LoadError>;
}

impl Load for InstructionLoader {
    fn load(&self) -> Result<InstructionSnapshot, LoadError> {
        Ok(self.load_at_start(&every_file)?.snapshot)
    }
}

/// What a session with `loads` loads when it reaches `path`, with a gate that
/// lets every file through.
fn reach(
    loader: &InstructionLoader,
    path: impl AsRef<Path>,
    loads: &[InstructionLoad],
) -> Option<InstructionLoad> {
    loader
        .load_reached(path.as_ref(), loads, &every_file)
        .expect("load reached")
}

#[test]
fn the_config_root_is_the_closest_git_root_or_the_working_directory() {
    let tmp = TempRoot::new();
    let cwd = tmp.mkdir("repo/crates/app");
    let root = || {
        let cwd = cwd.clone().try_into().unwrap();
        let root = verona_instructions::config_root(&cwd).unwrap();
        root.as_path().to_owned()
    };
    // The temporary directory is in no repository.
    assert_eq!(root(), cwd);
    tmp.mkdir("repo/.git");
    assert_eq!(root(), tmp.path().join("repo"));
    // A linked worktree or a submodule has a file.
    tmp.write("repo/crates/.git", "gitdir: elsewhere");
    assert_eq!(root(), tmp.path().join("repo/crates"));
    tmp.mkdir("repo/crates/app/.git");
    assert_eq!(root(), cwd);
}

/// A search that went on would find the repository around the directory, and
/// the settings, hooks and trust of that one would apply (#1482).
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_asked_for_git_stops_the_search() {
    let tmp = TempRoot::new();
    tmp.mkdir("repo/.git");
    // A link to itself, which root cannot follow either.
    let looped = tmp.path().join("repo/loop");
    std::os::unix::fs::symlink("loop", &looped).unwrap();
    let root = verona_instructions::config_root(&looped.clone().try_into().unwrap());
    let Err(DiscoverError::GitLookup { dir, .. }) = root else {
        panic!("{root:?}");
    };
    assert_eq!(dir, looped);

    // The loader resolves its directory, so that one has to exist.
    let deep = verona_testkit::checkout::dir_without_git_lookup(&tmp.path().join("repo"));
    let plan = InstructionLoader::new(&deep).plan();
    let Err(error @ LoadError::Discover(DiscoverError::GitLookup { .. })) = plan else {
        panic!("{plan:?}");
    };
    let expected = format!(
        "cannot tell whether {} is the root of a Git repository",
        deep.display()
    );
    assert_eq!(error.to_string(), expected);
    // With an explicit root there is nothing to look for.
    let plan = InstructionLoader::new(&deep).with_root(tmp.path()).plan();
    assert_eq!(plan.unwrap().root, tmp.path());
}

/// A path that does not exist or is a file holds no `.git` entry, so the
/// search goes on above it.
#[test]
fn a_path_that_is_no_directory_does_not_stop_the_search_for_git() {
    let tmp = TempRoot::new();
    tmp.mkdir("repo/.git");
    let file = tmp.write("repo/file", "");
    for path in [file, tmp.path().join("repo/missing")] {
        let root = verona_instructions::config_root(&path.try_into().unwrap()).unwrap();
        assert_eq!(root.as_path(), tmp.path().join("repo"));
    }
}

#[test]
fn loads_outermost_first_and_closest_last() {
    let tmp = TempRoot::new();
    tmp.write("outside/AGENTS.md", "outside the repo\n");
    tmp.mkdir("outside/repo/.git");
    let root_agents = tmp.write("outside/repo/AGENTS.md", "root agents\n");
    let a_claude = tmp.write("outside/repo/a/CLAUDE.md", "a claude\n");
    let b_agents = tmp.write("outside/repo/a/b/AGENTS.md", "b agents\n");
    let b_claude = tmp.write("outside/repo/a/b/CLAUDE.md", "b claude\n");
    tmp.write("outside/repo/a/b/c/AGENTS.md", "below cwd\n");
    let user = tmp.write("config/AGENTS.md", "user agents\n");

    let snapshot = InstructionLoader::new(tmp.path().join("outside/repo/a/b"))
        .with_user_dir(tmp.path().join("config"))
        .load()
        .expect("load");

    assert_eq!(
        paths(&snapshot),
        vec![user, root_agents, a_claude, b_agents.clone(), b_claude]
    );
    assert_eq!(snapshot.files[0].scope, InstructionScope::User);
    assert!(
        snapshot.files[1..]
            .iter()
            .all(|file| file.scope == InstructionScope::Project)
    );
    assert_eq!(snapshot.skipped, Vec::new());
    assert!(snapshot.truncation.is_none());

    let order = [
        "user agents",
        "root agents",
        "a claude",
        "b agents",
        "b claude",
    ];
    let positions: Vec<usize> = order
        .iter()
        .map(|text| snapshot.text.find(text).expect("text present"))
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(!snapshot.text.contains("outside the repo"));
    assert!(!snapshot.text.contains("below cwd"));
    assert!(snapshot.text.contains(&format!(
        "<!-- source: {} (project) -->\nb agents\n",
        b_agents.display()
    )));
}

#[test]
fn both_files_in_one_directory_are_loaded_agents_first() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    let agents = tmp.write("AGENTS.md", "agents\n");
    let claude = tmp.write("CLAUDE.md", "claude\n");

    let snapshot = InstructionLoader::new(tmp.path()).load().expect("load");

    assert_eq!(paths(&snapshot), vec![agents.clone(), claude.clone()]);
    assert_eq!(
        snapshot.text,
        format!(
            "<!-- source: {} (project) -->\nagents\n\n<!-- source: {} (project) -->\nclaude\n",
            agents.display(),
            claude.display()
        )
    );
    assert_eq!(snapshot.files[0].digest, digest_bytes(b"agents\n"));
    assert_eq!(snapshot.files[0].size, 7);
    assert_eq!(snapshot.files[0].included_bytes, 7);
    assert!(!snapshot.files[0].truncated);
}

#[test]
fn without_a_git_root_only_the_working_directory_is_searched() {
    let tmp = TempRoot::new();
    tmp.write("AGENTS.md", "parent\n");
    let own = tmp.write("work/AGENTS.md", "own\n");

    let snapshot = InstructionLoader::new(tmp.path().join("work"))
        .load()
        .expect("load");

    assert_eq!(paths(&snapshot), vec![own]);
}

#[test]
fn an_explicit_root_overrides_the_git_root() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    tmp.write("AGENTS.md", "git root\n");
    let ws = tmp.write("ws/AGENTS.md", "workspace\n");
    let member = tmp.write("ws/member/AGENTS.md", "member\n");

    let snapshot = InstructionLoader::new(tmp.path().join("ws/member"))
        .with_root(tmp.path().join("ws"))
        .load()
        .expect("load");

    assert_eq!(paths(&snapshot), vec![ws, member]);
}

#[test]
fn the_cap_cuts_the_closest_files_and_records_it() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    let outer = "o".repeat(20);
    let middle = "m".repeat(20);
    tmp.write("AGENTS.md", &outer);
    tmp.write("a/AGENTS.md", &middle);
    tmp.write("a/b/AGENTS.md", "closest");

    let snapshot = InstructionLoader::new(tmp.path().join("a/b"))
        .with_cap_bytes(30)
        .load()
        .expect("load");

    let summary: Vec<(u64, u64, bool)> = snapshot
        .files
        .iter()
        .map(|file| (file.size, file.included_bytes, file.truncated))
        .collect();
    assert_eq!(summary, vec![(20, 20, false), (20, 10, true), (7, 0, true)]);
    assert_eq!(
        snapshot.truncation,
        Some(Truncation {
            cap_bytes: ByteSize::new(30),
            requested_bytes: 47,
            included_bytes: 30,
            omitted_bytes: 17,
        })
    );
    assert_eq!(snapshot.cap_bytes, ByteSize::new(30));
    assert!(snapshot.text.contains(&format!("{outer}\n\n")));
    assert!(snapshot.text.contains(&format!(
        "{}\n<!-- truncated: included 10 of 20 bytes -->\n",
        "m".repeat(10)
    )));
    assert!(!snapshot.text.contains("closest"));
    // The full file is still digested, not just the included part.
    assert_eq!(snapshot.files[1].digest, digest_bytes(middle.as_bytes()));
}

#[test]
fn the_default_cap_is_32_kib() {
    let tmp = TempRoot::new();
    tmp.write("AGENTS.md", &"x".repeat(40 * 1024));

    let snapshot = InstructionLoader::new(tmp.path()).load().expect("load");

    assert_eq!(snapshot.cap_bytes, ByteSize::from_kib(32));
    assert_eq!(snapshot.files[0].included_bytes, 32 * 1024);
    assert_eq!(snapshot.truncation.map(|t| t.omitted_bytes), Some(8 * 1024));
}

#[test]
fn the_cap_cuts_on_a_character_boundary() {
    let tmp = TempRoot::new();
    // Each "é" is two bytes; a 5-byte cap must stop after two of them.
    tmp.write("AGENTS.md", "ééé");

    let snapshot = InstructionLoader::new(tmp.path())
        .with_cap_bytes(5)
        .load()
        .expect("load");

    assert_eq!(snapshot.files[0].included_bytes, 4);
    assert!(snapshot.files[0].truncated);
    assert!(snapshot.text.contains("éé\n<!-- truncated"));
}

/// A part of a word that must go could not be found any more after the cut.
#[test]
fn the_text_is_cleaned_before_the_cap_cuts_it() {
    struct Clean;
    impl FileGate for Clean {
        fn verdict(&self, _: &Candidate) -> Verdict {
            Verdict::Load
        }
        fn clean<'a>(&self, text: &'a str) -> Cow<'a, str> {
            text.replace("password", "***").into()
        }
    }

    let tmp = TempRoot::new();
    let text = "1234 password 5678";
    tmp.write("AGENTS.md", text);
    let loader = InstructionLoader::new(tmp.path()).with_cap_bytes(10);
    let snapshot = loader.load_at_start(&Clean).unwrap().snapshot;
    let end = "-->\n1234 *** 5\n<!-- truncated: included 10 of 13 bytes -->\n";
    assert!(snapshot.text.ends_with(end), "{}", snapshot.text);
    assert_eq!(snapshot.digest, snapshot.compute_digest());
    // The record is about the file as it is.
    assert_eq!(snapshot.files[0].digest, digest_bytes(text.as_bytes()));
    assert_eq!(snapshot.files[0].size, 18);
}

#[test]
fn stored_truncation_and_snapshot_keep_their_bytes() {
    let file = Candidate {
        path: PathBuf::from("AGENTS.md"),
        scope: InstructionScope::Project,
        importer: None,
    };
    let snapshot = InstructionSnapshot::assemble(
        vec![(file, "ééé".as_bytes().to_vec())],
        vec![],
        5,
        &every_file,
    );
    // Captured before the limit types changed in #939.
    let stored = r#"{"files":[{"path":"AGENTS.md","scope":"project","digest":"blake3:18f4885772e8bf39c511f9ecb6f9b7a183f7375b26a6161f9735f575a5b53d2c","size":6,"included_bytes":4,"truncated":true}],"skipped":[],"text":"<!-- source: AGENTS.md (project) -->\néé\n<!-- truncated: included 4 of 6 bytes -->\n","cap_bytes":5,"truncation":{"cap_bytes":5,"requested_bytes":6,"included_bytes":4,"omitted_bytes":2},"digest":"blake3:1840c91b7d360660dc4bdbd2bac1a7802e2551bb7b8d1e2b70675a309bda7cad"}"#;
    let decoded: InstructionSnapshot = serde_json::from_str(stored).unwrap();
    assert_eq!(serde_json::to_string(&decoded).unwrap(), stored);
    assert_eq!(decoded.compute_digest(), decoded.digest);
    assert_eq!(snapshot, decoded);
}

#[test]
fn the_snapshot_digest_is_stable() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    tmp.write("AGENTS.md", "one\n");
    tmp.write("a/CLAUDE.md", "two\n");
    let loader = InstructionLoader::new(tmp.path().join("a"));

    let first = loader.load().expect("load");
    let second = loader.load().expect("load");
    assert_eq!(first, second);
    assert_eq!(first.digest, first.compute_digest());

    tmp.write("a/CLAUDE.md", "changed\n");
    let changed = loader.load().expect("load");
    assert_ne!(changed.digest, first.digest);
}

#[test]
fn the_snapshot_digest_encoding_does_not_drift() {
    let file = |path: &str, text: &str| InstructionFile {
        path: PathBuf::from(path),
        scope: InstructionScope::Project,
        digest: digest_bytes(text.as_bytes()),
        size: u64::try_from(text.len()).expect("small"),
        included_bytes: u64::try_from(text.len()).expect("small"),
        truncated: false,
    };
    let snapshot = InstructionSnapshot {
        files: vec![
            file("/repo/AGENTS.md", "a\n"),
            file("/repo/CLAUDE.md", "b\n"),
        ],
        skipped: vec![SkippedFile {
            path: PathBuf::from("/repo/x/AGENTS.md"),
            scope: InstructionScope::Project,
            reason: "not a regular file".to_owned(),
        }],
        text: "<!-- source: /repo/AGENTS.md (project) -->\na\n".to_owned(),
        cap_bytes: ByteSize::from_kib(32),
        truncation: None,
        // `compute_digest` reads every field but this one.
        digest: digest_bytes(b""),
    };

    // A golden value: if this changes, bump the digest domain version.
    assert_eq!(snapshot.compute_digest().to_prefixed(), GOLDEN_DIGEST);
}

#[test]
fn digests_serialize_with_the_blake3_prefix() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    tmp.write("AGENTS.md", "a\n");
    let snapshot = InstructionLoader::new(tmp.path()).load().expect("load");

    // The text written before the digests had a type: `blake3:` and the
    // digest of `a\n`.
    let file_digest = "blake3:81c4b7f7e0549f1514e9cae97cf40cf133920418d3dc71bedbf60ec9bd6148cb";
    let json = serde_json::to_value(&snapshot).expect("serialize");
    assert_eq!(json["files"][0]["digest"], file_digest);
    assert_eq!(json["digest"], snapshot.compute_digest().to_prefixed());
    assert_eq!(
        serde_json::from_value::<InstructionSnapshot>(json.clone()).expect("deserialize"),
        snapshot
    );

    let mut bare = json;
    bare["files"][0]["digest"] = file_digest.trim_start_matches("blake3:").into();
    assert!(serde_json::from_value::<InstructionSnapshot>(bare).is_err());
}

const GOLDEN_DIGEST: &str =
    "blake3:7914269ddba1b9a1a6ec3980a4c505ca10cb775bbe42d1bcd532d45b1d18add0";

#[cfg(unix)]
#[test]
fn symlink_loops_are_skipped_without_hanging() {
    use std::os::unix::fs::symlink;

    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    let root_agents = tmp.write("AGENTS.md", "root\n");
    // A file that links to itself.
    let looped = tmp.path().join("CLAUDE.md");
    symlink(&looped, &looped).expect("symlink");
    // A directory link back to its parent, used in the working directory.
    tmp.mkdir("a");
    symlink(tmp.path(), tmp.path().join("a/up")).expect("symlink");
    // A dangling link.
    symlink(tmp.path().join("missing"), tmp.path().join("a/AGENTS.md")).expect("symlink");

    let snapshot = InstructionLoader::new(tmp.path().join("a/up/a/up/a"))
        .load()
        .expect("load");

    assert_eq!(paths(&snapshot), vec![root_agents]);
    let skipped: Vec<(&Path, &str)> = snapshot
        .skipped
        .iter()
        .map(|s| (s.path.as_path(), s.reason.as_str()))
        .collect();
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    assert_eq!(skipped[0].0, looped);
    assert_eq!(skipped[1].0, tmp.path().join("a/AGENTS.md"));
    assert_eq!(skipped[1].1, "dangling symbolic link");
}

#[cfg(unix)]
#[test]
fn two_names_for_one_file_load_once() {
    use std::os::unix::fs::symlink;

    let tmp = TempRoot::new();
    let agents = tmp.write("AGENTS.md", "shared\n");
    symlink(&agents, tmp.path().join("CLAUDE.md")).expect("symlink");

    let snapshot = InstructionLoader::new(tmp.path()).load().expect("load");

    assert_eq!(paths(&snapshot), vec![agents]);
    assert_eq!(snapshot.text.matches("shared").count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn two_names_for_one_unreadable_file_are_both_reported() {
    use std::os::unix::fs::symlink;

    let tmp = TempRoot::new();
    // A regular file that opens but cannot be read, even by root.
    symlink("/proc/self/mem", tmp.path().join("AGENTS.override.md")).unwrap();
    symlink("AGENTS.override.md", tmp.path().join("CLAUDE.md")).unwrap();

    let snapshot = InstructionLoader::new(tmp.path()).load().unwrap();

    let skipped: Vec<_> = snapshot.skipped.into_iter().map(|file| file.path).collect();
    assert_eq!(
        skipped,
        ["AGENTS.override.md", "CLAUDE.md"].map(|name| tmp.path().join(name))
    );
}

#[test]
fn a_directory_named_agents_md_is_skipped() {
    let tmp = TempRoot::new();
    tmp.mkdir("AGENTS.md");

    let snapshot = InstructionLoader::new(tmp.path()).load().expect("load");

    assert!(snapshot.is_empty());
    assert_eq!(snapshot.skipped.len(), 1);
    assert_eq!(snapshot.skipped[0].reason, "not a regular file");
}

#[test]
fn a_missing_working_directory_is_an_error() {
    let tmp = TempRoot::new();
    let result = InstructionLoader::new(tmp.path().join("nope")).load();
    assert!(result.is_err());
}

#[test]
fn a_reached_path_loads_each_new_file_outermost_first() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    let root_agents = tmp.write("AGENTS.md", "root\n");
    tmp.write("src/main.rs", "fn main() {}\n");
    let outer = tmp.write("crates/AGENTS.md", "all crates\n");
    let inner = tmp.write("crates/x/AGENTS.md", "crate x\n");
    tmp.write("crates/x/src/lib.rs", "\n");
    let loader = InstructionLoader::new(tmp.path());
    let start = [loader.load_at_start(&every_file).expect("load")];
    assert_eq!(
        paths(&start[0].snapshot),
        std::slice::from_ref(&root_agents)
    );

    // A file below a directory with its own instructions, including a file
    // that does not exist yet.
    for touched in ["crates/x/src/lib.rs", "crates/x/src/new.rs", "crates/x"] {
        let found = reach(&loader, touched, &start).expect("new files");
        let expected = [outer.clone(), inner.clone()];
        assert_eq!(paths(&found.snapshot), expected, "{touched}");
        assert_eq!(found.names, expected, "{touched}");
        assert_eq!(found.root, tmp.path());
        assert_eq!(found.directory, tmp.path().join("crates/x"));
        let text = &found.snapshot.text;
        assert!(text.find("all crates") < text.find("crate x"), "{text}");
    }

    // The files of the outer directory alone, and then the inner ones.
    let first = reach(&loader, "crates/y/lib.rs", &start).expect("new files");
    assert_eq!(paths(&first.snapshot), [outer]);
    assert_eq!(first.directory, tmp.path().join("crates"));
    let loads = [start[0].clone(), first];
    let second = reach(&loader, "crates/x/src/lib.rs", &loads).expect("new files");
    assert_eq!(paths(&second.snapshot), std::slice::from_ref(&inner));

    // Nothing new, and nothing for a path outside the root.
    assert_eq!(reach(&loader, tmp.path().join("src/main.rs"), &start), None);
    let other = TempRoot::new();
    other.write("AGENTS.md", "elsewhere\n");
    let outside = other.path().join("AGENTS.md");
    assert_eq!(reach(&loader, outside, &start), None);
    assert!(start[0].snapshot.contains(&root_agents));
    assert!(!start[0].snapshot.contains(&inner));
}

/// The gate has the last word about each new file, an import too.
#[test]
fn a_file_that_the_gate_skips_is_reported_and_its_imports_are_not_followed() {
    let tmp = TempRoot::new();
    tmp.write("AGENTS.md", "root\n");
    let agents = tmp.write("sub/AGENTS.md", "sub agents\n");
    let claude = tmp.write("sub/CLAUDE.md", "sub claude @one.md @two.md\n");
    let one = tmp.write("sub/one.md", "one @three.md\n");
    let two = tmp.write("sub/two.md", "two\n");
    tmp.write("sub/three.md", "three\n");
    let loader = InstructionLoader::new(tmp.path());
    let start = [loader.load_at_start(&every_file).unwrap()];
    let asked = std::cell::RefCell::new(Vec::new());
    let gate = |file: &Candidate| {
        asked.borrow_mut().push(file.path.clone());
        if file.path == agents || file.path == one {
            let reason = "not this one".into();
            Verdict::Skip { reason }
        } else {
            Verdict::Load
        }
    };
    let found = loader.load_reached(Path::new("sub"), &start, &gate);
    let found = found.unwrap().expect("new files");
    assert_eq!(paths(&found.snapshot), [claude.clone(), two.clone()]);
    let skipped = [&agents, &one].map(|path| SkippedFile {
        path: path.clone(),
        scope: InstructionScope::Project,
        reason: "not this one".into(),
    });
    assert_eq!(found.snapshot.skipped, skipped);
    assert!(!found.snapshot.text.contains("three"));
    assert_eq!(asked.into_inner(), [agents, claude, one, two]);
}

/// A name that was skipped is not one that the session has, also when the same
/// load brought in the other file of that directory.
#[test]
fn a_skipped_instruction_file_is_loaded_once_it_can_be() {
    let tmp = TempRoot::new();
    tmp.write("AGENTS.md", "root\n");
    let agents = tmp.write("sub/AGENTS.md", "sub agents\n");
    let claude = tmp.write("sub/CLAUDE.md", "sub claude\n");
    let loader = InstructionLoader::new(tmp.path());
    let mut loads = vec![loader.load_at_start(&every_file).unwrap()];
    let gate = |file: &Candidate| {
        if file.path == agents {
            let reason = "not this one".into();
            Verdict::Skip { reason }
        } else {
            Verdict::Load
        }
    };
    let found = loader.load_reached(Path::new("sub"), &loads, &gate);
    let found = found.unwrap().expect("new files");
    assert_eq!(found.names, std::slice::from_ref(&claude));
    loads.push(found);
    // The same answer is not reported again.
    let found = loader.load_reached(Path::new("sub"), &loads, &gate);
    assert_eq!(found.unwrap(), None);
    let found = reach(&loader, "sub", &loads).expect("the skipped file");
    assert_eq!(paths(&found.snapshot), std::slice::from_ref(&agents));
    loads.push(found);
    assert_eq!(reach(&loader, "sub", &loads), None);
}

/// Whether an override is blank takes opening it, so the gate comes first. One
/// that it skips replaces `AGENTS.md` like any other that cannot be read.
#[test]
fn an_override_that_the_gate_skips_is_not_opened_and_agents_md_stays_unused() {
    let tmp = TempRoot::new();
    let agents = tmp.write("sub/AGENTS.md", "sub agents\n");
    let blank = tmp.write("sub/AGENTS.override.md", " \n");
    let loader = InstructionLoader::new(tmp.path());
    let start = [loader.load_at_start(&every_file).unwrap()];
    let found = reach(&loader, "sub", &start).expect("new files");
    assert_eq!(paths(&found.snapshot), [agents]);
    let gate = |file: &Candidate| {
        assert_eq!(file.path, blank);
        let reason = "not this one".into();
        Verdict::Skip { reason }
    };
    let found = loader.load_reached(Path::new("sub"), &start, &gate);
    let found = found.unwrap().expect("a skipped record");
    assert!(found.snapshot.is_empty());
    let skipped = SkippedFile {
        path: blank.clone(),
        scope: InstructionScope::Project,
        reason: "not this one".into(),
    };
    assert_eq!(found.snapshot.skipped, [skipped]);
}

/// The start asks about each file as a later load does, about the user's too,
/// and says which file names an import.
#[test]
fn the_gate_decides_about_each_file_at_the_start() {
    use verona_instructions::layouts::HarnessHomes;

    let tmp = TempRoot::new();
    let blank = tmp.write("home/.codex/AGENTS.override.md", " \n");
    tmp.write("home/.codex/AGENTS.md", "replaced\n");
    let user = tmp.write("home/.claude/CLAUDE.md", "user @notes.md\n");
    let notes = tmp.write("home/.claude/notes.md", "notes\n");
    let agents = tmp.write("repo/AGENTS.override.md", "\n");
    let claude = tmp.write("repo/CLAUDE.md", "claude @one.md\n");
    let one = tmp.write("repo/one.md", "one @two.md\n");
    let two = tmp.write("repo/two.md", "two\n");
    let asked = std::cell::RefCell::new(Vec::new());
    let gate = |file: &Candidate| {
        asked.borrow_mut().push(file.clone());
        if [&blank, &notes, &agents, &two].contains(&&file.path) {
            let reason = "not this one".into();
            Verdict::Skip { reason }
        } else {
            Verdict::Load
        }
    };
    let loader = InstructionLoader::new(tmp.path().join("repo"))
        .with_harness_homes(HarnessHomes::under(tmp.path().join("home")));
    let load = loader.load_at_start(&gate).unwrap();
    assert_eq!(
        paths(&load.snapshot),
        [&user, &claude, &one].map(Clone::clone)
    );
    assert_eq!(load.names, [user.clone(), claude.clone()]);
    let skipped: Vec<_> = load
        .snapshot
        .skipped
        .iter()
        .map(|file| &file.path)
        .collect();
    assert_eq!(skipped, [&blank, &notes, &agents, &two]);

    let (person, project) = (InstructionScope::User, InstructionScope::Project);
    let file = |path: &Path, scope, importer: Option<&Path>| Candidate {
        path: path.to_owned(),
        scope,
        importer: importer.map(Path::to_owned),
    };
    let expected = [
        // Whether an override is blank takes opening it.
        file(&blank, person, None),
        file(&agents, project, None),
        file(&blank, person, None),
        file(&user, person, None),
        file(&notes, person, Some(&user)),
        file(&agents, project, None),
        file(&claude, project, None),
        file(&one, project, Some(&claude)),
        file(&two, project, Some(&one)),
    ];
    assert_eq!(asked.into_inner(), expected);
}

/// The text goes by the name that let it in, and not by an earlier one for the
/// same file that the gate skipped.
#[cfg(unix)]
#[test]
fn a_name_that_the_gate_skips_does_not_stand_for_the_text() {
    let tmp = TempRoot::new();
    let claude = tmp.write("project/CLAUDE.md", "project rules\n");
    tmp.mkdir("user");
    let alias = tmp.path().join("user/CLAUDE.md");
    std::os::unix::fs::symlink(&claude, &alias).unwrap();
    let gate = |file: &Candidate| match file.scope {
        InstructionScope::User => Verdict::Skip {
            reason: "not this one".into(),
        },
        InstructionScope::Project => Verdict::Load,
    };
    let loader =
        InstructionLoader::new(tmp.path().join("project")).with_user_dir(tmp.path().join("user"));
    let load = loader.load_at_start(&gate).unwrap();
    assert_eq!(paths(&load.snapshot), std::slice::from_ref(&claude));
    assert_eq!(load.snapshot.files[0].scope, InstructionScope::Project);
    assert_eq!(load.names, [claude]);
    assert_eq!(load.snapshot.skipped[0].path, alias);
}

/// The names of a load are followed once, so an import that did not fit then
/// does not come in when the same directory is reached again.
#[test]
fn reaching_a_directory_again_does_not_retry_an_import_that_did_not_fit() {
    let tmp = TempRoot::new();
    tmp.write("CLAUDE.md", "@sub/a @sub/b");
    let a = tmp.write("sub/a", &"a".repeat(30));
    let b = tmp.write("sub/b", &"b".repeat(30));
    tmp.write("sub/inner/CLAUDE.md", "@one @two");
    let one = tmp.write("sub/inner/one", &"1".repeat(30));
    let two = tmp.write("sub/inner/two", &"2".repeat(30));
    let loader = InstructionLoader::new(tmp.path()).with_cap_bytes(50);
    let mut loads = vec![loader.load_at_start(&every_file).unwrap()];
    assert!(loads[0].snapshot.contains(&a) && !loads[0].snapshot.contains(&b));
    assert_eq!(reach(&loader, "sub/file", &loads), None);
    let found = reach(&loader, "sub/inner/file", &loads).unwrap();
    assert!(found.snapshot.contains(&one) && !found.snapshot.contains(&two));
    loads.push(found);
    assert_eq!(reach(&loader, "sub/inner/file", &loads), None);
}

/// A session can go on in another checkout of its project. The loads are
/// stored in between.
#[test]
fn the_files_of_a_stored_load_are_known_in_another_checkout() {
    let write = |tmp: &TempRoot| {
        tmp.write("AGENTS.md", "root\n");
        tmp.write("sub/CLAUDE.md", "sub @rules.md @missing.md\n");
        tmp.write("sub/rules.md", "rules\n");
        tmp.write("sub/inner/AGENTS.md", "inner\n")
    };
    let (old, new) = (TempRoot::new(), TempRoot::new());
    write(&old);
    let inner = write(&new);
    let loader = InstructionLoader::new(old.path());
    let mut loads = vec![loader.load_at_start(&every_file).unwrap()];
    loads.push(reach(&loader, "sub/file", &loads).unwrap());
    assert_eq!(loads[1].snapshot.files.len(), 2);
    assert_eq!(loads[1].snapshot.skipped.len(), 1);

    let stored = serde_json::to_vec(&loads).unwrap();
    let loads: Vec<InstructionLoad> = serde_json::from_slice(&stored).unwrap();
    let loader = InstructionLoader::new(new.path());
    assert_eq!(reach(&loader, "sub/file", &loads), None);
    let found = reach(&loader, "sub/inner/file", &loads).unwrap();
    assert_eq!(paths(&found.snapshot), [inner]);
}

#[cfg(unix)]
#[test]
fn a_broken_file_in_a_reached_directory_is_reported_once() {
    use std::os::unix::fs::symlink;

    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    tmp.write("AGENTS.md", "root\n");
    tmp.mkdir("child");
    let dangling = tmp.path().join("child/AGENTS.md");
    symlink(tmp.path().join("missing"), &dangling).expect("symlink");
    let loader = InstructionLoader::new(tmp.path());
    let mut loads = vec![loader.load_at_start(&every_file).expect("load")];

    let found = reach(&loader, "child/new.rs", &loads).expect("a skipped record");
    assert!(found.snapshot.is_empty());
    assert_eq!(found.directory, tmp.path().join("child"));
    let [skipped] = found.snapshot.skipped.as_slice() else {
        panic!("one skipped file: {:?}", found.snapshot.skipped);
    };
    assert_eq!(skipped.path, dangling);
    assert_eq!(skipped.reason, "dangling symbolic link");

    // Once the session has reported it, it is not reported again.
    loads.push(found);
    assert_eq!(reach(&loader, "child/new.rs", &loads), None);
}

#[test]
fn claude_imports_recursively_track_sources_and_detect_cycles_through_aliases() {
    let tmp = TempRoot::new();
    let root = tmp.write("CLAUDE.md", "See @docs/one.md and @docs/one.md.");
    let first = tmp.write("docs/one.md", "From one @nested/two.md");
    let second = tmp.write("docs/nested/two.md", "From two @../../CLAUDE.md");
    let snapshot = InstructionLoader::new(tmp.path()).load().unwrap();
    assert_eq!(paths(&snapshot), vec![root, first, second]);
    assert_eq!(snapshot.skipped.len(), 1);
    assert!(snapshot.skipped[0].reason.contains("cycle"));
    assert!(snapshot.text.contains("From two"));
}

#[test]
fn a_later_load_respects_precedence_and_excludes_loaded_imports() {
    use verona_instructions::imports::{InstructionSettings, Precedence};
    let tmp = TempRoot::new();
    let root = tmp.write("CLAUDE.md", "@shared.md");
    let shared = tmp.write("shared.md", "shared");
    let agents = tmp.write("AGENTS.md", "root agents");
    let sub_agents = tmp.write("sub/AGENTS.md", "sub agents");
    let sub_claude = tmp.write("sub/CLAUDE.md", "sub @../shared.md");
    let loader = InstructionLoader::new(tmp.path()).with_settings(InstructionSettings {
        precedence: Precedence::AgentsLast,
        ..InstructionSettings::default()
    });
    let start = [loader.load_at_start(&every_file).unwrap()];
    assert_eq!(paths(&start[0].snapshot), [root, shared, agents]);
    let later = reach(&loader, tmp.path().join("sub/file.rs"), &start).unwrap();
    assert_eq!(paths(&later.snapshot), [sub_claude, sub_agents]);
}

#[test]
fn shorter_paths_can_reach_descendants_previously_skipped_at_the_depth_limit() {
    let tmp = TempRoot::new();
    tmp.write("CLAUDE.md", "@a.md @d.md");
    tmp.write("a.md", "@b.md");
    tmp.write("b.md", "@c.md");
    tmp.write("c.md", "@d.md");
    tmp.write("d.md", "@e.md");
    tmp.write("e.md", "Reached by shorter path");
    let snapshot = InstructionLoader::new(tmp.path()).load().unwrap();
    assert_eq!(snapshot.files.len(), 6);
    assert!(snapshot.text.contains("Reached by shorter path"));
    assert!(snapshot.skipped.iter().any(|s| s.reason.contains("4 hops")));
}

#[cfg(unix)]
#[test]
fn external_files_require_host_authorization_after_symlink_resolution() {
    use verona_instructions::imports::InstructionSettings;
    let tmp = TempRoot::new();
    let root = tmp.write("repo/CLAUDE.md", "@personal.md @../other.md");
    let approved = tmp.write("personal.md", "Allowed fixture");
    tmp.write("other.md", "Private fixture");
    std::os::unix::fs::symlink(&approved, tmp.path().join("repo/personal.md")).unwrap();
    let loader = InstructionLoader::new(root.parent().unwrap());
    let denied = loader.load().unwrap();
    assert_eq!(denied.skipped.len(), 2);
    assert!(!denied.text.contains("Allowed fixture"));
    let allowed = loader
        .with_settings(InstructionSettings {
            external_imports: vec![approved.try_into().unwrap()],
            ..InstructionSettings::default()
        })
        .load()
        .unwrap();
    assert!(allowed.text.contains("Allowed fixture"));
    assert!(!allowed.text.contains("Private fixture"));
    assert_eq!(allowed.skipped.len(), 1);
}

#[test]
fn an_import_on_the_line_after_a_comment_needs_the_same_authorization() {
    use verona_instructions::imports::InstructionSettings;
    let tmp = TempRoot::new();
    let root = tmp.write(
        "repo/CLAUDE.md",
        "<!-- @hidden.md -->\n@rules.md\n\n<!-- c -->\n@../other.md\n",
    );
    let rules = tmp.write("repo/rules.md", "Rules fixture");
    tmp.write("repo/hidden.md", "Hidden fixture");
    let other = tmp.write("other.md", "Outside fixture");
    let loader = InstructionLoader::new(root.parent().unwrap());
    let denied = loader.load().unwrap();
    assert_eq!(paths(&denied), [root.clone(), rules.clone()]);
    assert_eq!(denied.skipped.len(), 1);
    assert_eq!(denied.skipped[0].path, tmp.path().join("repo/../other.md"));
    assert!(denied.skipped[0].reason.contains("host authorization"));
    let allowed = loader
        .with_settings(InstructionSettings {
            external_imports: vec![other.try_into().unwrap()],
            ..InstructionSettings::default()
        })
        .load()
        .unwrap();
    assert_eq!(allowed.files.len(), 3);
    assert!(allowed.text.contains("Outside fixture"));
    assert_eq!(allowed.skipped, []);
}

#[test]
fn home_imports_expand_against_the_host_supplied_home_only() {
    use verona_instructions::{imports::InstructionSettings, layouts::HarnessHomes};
    let tmp = TempRoot::new();
    tmp.write("repo/CLAUDE.md", "@~/notes/rules.md");
    let rules = tmp.write("home/notes/rules.md", "Home rules fixture");
    let settings = InstructionSettings {
        external_imports: vec![rules.clone().try_into().unwrap()],
        ..InstructionSettings::default()
    };
    let loader = InstructionLoader::new(tmp.path().join("repo")).with_settings(settings);
    // With no home from the host, `~` has nothing to expand to, whatever the
    // test process's own home directory is.
    let without = loader.load().unwrap();
    assert!(!without.contains(&rules));
    assert_eq!(
        without.skipped,
        [SkippedFile {
            path: PathBuf::from("~/notes/rules.md"),
            scope: InstructionScope::Project,
            reason: "instruction import needs a home directory".into(),
        }]
    );
    let with = loader
        .with_harness_homes(HarnessHomes::under(tmp.path().join("home")))
        .load()
        .unwrap();
    assert!(with.contains(&rules));
    assert!(with.text.contains("Home rules fixture"));
    assert_eq!(with.skipped, []);
}

/// An entry with `~/` allows the same file as its absolute path does, however
/// the file is imported.
#[test]
fn an_external_import_below_the_home_directory_allows_the_file_there() {
    use verona_instructions::{imports::InstructionSettings, layouts::HarnessHomes};
    let tmp = TempRoot::new();
    let rules = tmp.write("home/notes/rules.md", "Home rules fixture");
    tmp.write("home/notes/other.md", "Private fixture");
    for (dir, import) in [
        ("tilde", "~/notes/rules.md".to_owned()),
        ("absolute", rules.display().to_string()),
    ] {
        let text = format!("@{import} @~/notes/other.md");
        let root = tmp.write(&format!("{dir}/CLAUDE.md"), &text);
        let entry = PathBuf::from("~/notes/rules.md");
        let settings = InstructionSettings {
            external_imports: vec![entry.clone().try_into().unwrap()],
            ..InstructionSettings::default()
        };
        let loader = InstructionLoader::new(root.parent().unwrap()).with_settings(settings);
        let home = tmp.path().join("home");
        let with = loader.clone().with_harness_homes(HarnessHomes::under(home));
        assert_eq!(with.external_imports().count(), 1);
        let with = with.load().unwrap();
        assert_eq!(paths(&with), [root.clone(), rules.clone()], "{dir}");
        assert_eq!(with.skipped.len(), 1, "{dir}: {:?}", with.skipped);

        // Without a home directory, the entry is reported and allows nothing. A
        // relative one is none.
        let relative = HarnessHomes::under("home");
        for without in [loader.clone(), loader.with_harness_homes(relative)] {
            assert_eq!(without.external_imports().count(), 0);
            let start = [without.load_at_start(&every_file).unwrap()];
            assert_eq!(paths(&start[0].snapshot), std::slice::from_ref(&root));
            let unusable = SkippedFile {
                path: entry.clone(),
                scope: InstructionScope::User,
                reason: "an entry of `external_imports`, in the [instructions] settings, needs a \
                         home directory"
                    .into(),
            };
            let skipped = &start[0].snapshot.skipped;
            let reports = skipped.iter().filter(|file| **file == unusable);
            assert_eq!(reports.count(), 1, "{dir}: {skipped:?}");
            // A later load does not say it again.
            assert_eq!(reach(&without, "new.rs", &start), None);
        }
    }
}

/// A listed file can be missing because of a typing mistake, or on one of
/// several machines. The load goes on without it and says so, once.
#[test]
fn an_external_import_that_cannot_be_resolved_is_reported_and_allows_nothing() {
    use verona_instructions::{imports::InstructionSettings, layouts::HarnessHomes};
    let tmp = TempRoot::new();
    let good = tmp.write("home/good.md", "Good rules");
    let rules = tmp.write("home/rules.md", "Unlisted rules");
    let root = tmp.write("repo/CLAUDE.md", "@~/good.md @~/rules.md @~/late.md");
    let entries = [
        PathBuf::from("~/rulse.md"),
        PathBuf::from("~/late.md"),
        rules.join("below.md"),
        good.clone(),
    ];
    let settings = InstructionSettings {
        external_imports: entries
            .iter()
            .map(|entry| entry.clone().try_into().unwrap())
            .collect(),
        ..InstructionSettings::default()
    };
    let home = tmp.path().join("home");
    let loader = InstructionLoader::new(root.parent().unwrap())
        .with_settings(settings)
        .with_harness_homes(HarnessHomes::under(&home));
    let report = |entry: &Path, file: &Path| SkippedFile {
        path: entry.to_owned(),
        scope: InstructionScope::User,
        reason: format!(
            "an entry of `external_imports`, in the [instructions] settings, allows nothing, \
             because it cannot be resolved: {}. Correct the entry if it should name another file.",
            fs::metadata(file).unwrap_err()
        ),
    };
    let missing = report(&entries[0], &home.join("rulse.md"));
    let late = report(&entries[1], &home.join("late.md"));
    let below = report(&entries[2], &entries[2]);
    assert_ne!(missing.reason, below.reason);

    let start = [loader.load_at_start(&every_file).unwrap()];
    let snapshot = &start[0].snapshot;
    assert_eq!(paths(snapshot), [root.clone(), good.clone()]);
    // The imports of the two files come first.
    let (imports, reports) = snapshot.skipped.split_at(2);
    assert!(imports[0].reason.contains("authorization"), "{imports:?}");
    assert_eq!(imports[1].path, home.join("late.md"));
    assert_eq!(reports, [missing.clone(), late, below.clone()]);
    // A later load does not say it again.
    assert_eq!(reach(&loader, "new.rs", &start), None);

    // The entry counts once the file is there.
    let late = tmp.write("home/late.md", "Late rules");
    let snapshot = loader.load().unwrap();
    assert_eq!(paths(&snapshot), [root, good, late]);
    assert_eq!(snapshot.skipped[1..], [missing, below]);
}

/// An entry allows one file. One for a directory allows none of the files in it,
/// so it is reported too, also when a link leads to the directory.
#[cfg(unix)]
#[test]
fn an_external_import_of_a_directory_is_reported_and_allows_no_file_in_it() {
    use verona_instructions::imports::InstructionSettings;
    let tmp = TempRoot::new();
    let rules = tmp.write("notes/rules.md", "Outside rules");
    let root = tmp.write("repo/CLAUDE.md", &format!("@{}", rules.display()));
    let directory = tmp.path().join("notes");
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink("notes", &link).unwrap();
    let load = |entries: &[&PathBuf]| {
        let settings = InstructionSettings {
            external_imports: entries
                .iter()
                .map(|entry| (*entry).clone().try_into().unwrap())
                .collect(),
            ..InstructionSettings::default()
        };
        let loader = InstructionLoader::new(root.parent().unwrap()).with_settings(settings);
        loader.load().unwrap()
    };
    let snapshot = load(&[&directory, &link]);
    assert_eq!(paths(&snapshot), std::slice::from_ref(&root));
    let reports = [directory, link].map(|path| SkippedFile {
        path,
        scope: InstructionScope::User,
        reason: "an entry of `external_imports`, in the [instructions] settings, allows nothing, \
                 because it leads to a directory. List each file by its own path."
            .into(),
    });
    assert!(snapshot.skipped[0].reason.contains("authorization"));
    assert_eq!(snapshot.skipped[1..], reports);

    let snapshot = load(&[&rules]);
    assert_eq!(paths(&snapshot), [root.clone(), rules]);
    assert_eq!(snapshot.skipped, []);
}

/// The gate can refuse an entry, which then allows nothing. The report is about
/// the entry, also when an instruction file has the same path.
#[cfg(unix)]
#[test]
fn an_external_import_that_the_gate_skips_is_reported_and_allows_nothing() {
    use verona_instructions::{imports::InstructionSettings, layouts::HarnessHomes};
    use verona_types::AbsolutePath;

    /// Refuses the entries that name something in this directory.
    struct Outside(PathBuf);
    impl FileGate for Outside {
        fn verdict(&self, _: &Candidate) -> Verdict {
            Verdict::Load
        }

        fn entry_verdict(&self, entry: &AbsolutePath) -> Verdict {
            if entry.as_path().starts_with(&self.0) {
                let reason = "this gate says so".into();
                Verdict::Skip { reason }
            } else {
                Verdict::Load
            }
        }
    }

    let tmp = TempRoot::new();
    tmp.write("rules.md", "Outside rules");
    let agents = tmp.write("repo/AGENTS.md", "@listed.md");
    let repo = agents.parent().unwrap();
    let claude = repo.join("CLAUDE.md");
    std::os::unix::fs::symlink("AGENTS.md", &claude).unwrap();
    std::os::unix::fs::symlink("../rules.md", repo.join("listed.md")).unwrap();
    let entries = [
        claude.clone(),
        "~/repo/listed.md".into(),
        "~/repo/none.md".into(),
    ];
    let settings = InstructionSettings {
        external_imports: entries
            .iter()
            .map(|entry| entry.clone().try_into().unwrap())
            .collect(),
        ..InstructionSettings::default()
    };
    let loader = InstructionLoader::new(repo)
        .with_settings(settings)
        .with_harness_homes(HarnessHomes::under(tmp.path()));
    let load = loader.load_at_start(&Outside(repo.to_owned())).unwrap();
    assert_eq!(paths(&load.snapshot), std::slice::from_ref(&agents));
    let skipped = &load.snapshot.skipped;
    assert_eq!(skipped[0].path, repo.join("listed.md"));
    assert!(skipped[0].reason.contains("authorization"), "{skipped:?}");
    let reports = entries.map(|path| SkippedFile {
        path,
        scope: InstructionScope::User,
        reason: "an entry of `external_imports`, in the [instructions] settings, allows nothing, \
                 because this gate says so"
            .into(),
    });
    assert_eq!(skipped[1..], reports);
    // The load followed both names of the project's file.
    assert_eq!(load.names, [agents, claude]);
}

#[test]
fn an_external_import_is_an_absolute_path_or_starts_with_the_home_directory() {
    use verona_instructions::imports::InstructionSettings;
    let settings = |entry: &str| {
        serde_json::from_value::<InstructionSettings>(serde_json::json!({
            "external_imports": ["/notes/rules.md", entry],
        }))
    };
    for entry in [
        "/rules.md",
        "~/rules.md",
        "~/notes/rules.md",
        "~/../rules.md",
    ] {
        let read = settings(entry).unwrap().external_imports;
        assert_eq!(read[1], PathBuf::from(entry).try_into().unwrap());
    }
    for entry in [
        "rules.md",
        "./rules.md",
        "../rules.md",
        "~me/rules.md",
        "$HOME/rules.md",
        "~",
        "~/",
        "",
    ] {
        assert_eq!(
            settings(entry).unwrap_err().to_string(),
            format!("{entry:?} is neither an absolute path nor `~/` followed by a path")
        );
    }
}

#[test]
fn oversized_import_does_not_consume_the_budget_for_smaller_files() {
    let tmp = TempRoot::new();
    tmp.write("CLAUDE.md", "@big @ok");
    tmp.write("big", &"x".repeat(2048));
    let ok = tmp.write("ok", "small");
    let s = InstructionLoader::new(tmp.path())
        .with_cap_bytes(30)
        .load()
        .unwrap();
    assert!(s.contains(&ok));
    assert!(s.skipped.iter().any(|f| f.reason.contains("byte budget")));
}

#[cfg(unix)]
#[test]
fn aliased_claude_entry_expands_imports_in_both_precedence_orders() {
    use verona_instructions::imports::{InstructionSettings, Precedence};
    let tmp = TempRoot::new();
    tmp.write("AGENTS.md", "See @rules.md.");
    tmp.write("rules.md", "Imported via the Claude alias.");
    std::os::unix::fs::symlink("AGENTS.md", tmp.path().join("CLAUDE.md")).unwrap();
    for precedence in [Precedence::ClaudeLast, Precedence::AgentsLast] {
        let snapshot = InstructionLoader::new(tmp.path())
            .with_settings(InstructionSettings {
                precedence,
                ..InstructionSettings::default()
            })
            .load()
            .unwrap();
        assert_eq!(snapshot.files.len(), 2);
        assert!(snapshot.text.contains("Imported via the Claude alias."));
    }
}

#[test]
fn a_new_instruction_root_can_reach_previously_depth_or_budget_limited_imports() {
    let tmp = TempRoot::new();
    tmp.write("CLAUDE.md", "@a @big");
    tmp.write("a", "@b");
    tmp.write("b", "@c");
    tmp.write("c", "@d");
    tmp.write("d", "@e");
    let e = tmp.write("e", "ok");
    let big = tmp.write("big", &"x".repeat(25));
    tmp.write("sub/CLAUDE.md", "@../d @../big");
    let loader = InstructionLoader::new(tmp.path()).with_cap_bytes(30);
    let start = [loader.load_at_start(&every_file).unwrap()];
    let startup = &start[0].snapshot;
    assert!(startup.skipped.iter().any(|s| s.reason.contains("4 hops")));
    assert!(
        startup
            .skipped
            .iter()
            .any(|s| s.reason.contains("byte budget"))
    );
    let later = reach(&loader, tmp.path().join("sub/file"), &start).unwrap();
    let later = later.snapshot;
    assert!(later.contains(&e));
    assert!(later.contains(&big));
    assert!(!later.contains(&tmp.path().join("d")));
}

#[test]
fn a_shared_import_rechecks_descendants_in_each_scope() {
    use verona_instructions::imports::InstructionSettings;
    let tmp = TempRoot::new();
    let shared = tmp.write("project/shared.md", "@rules.md");
    let rules = tmp.write("project/rules.md", "Project descendant.");
    tmp.write("user/CLAUDE.md", &format!("@{}", shared.display()));
    tmp.write("project/CLAUDE.md", "@shared.md");
    let snapshot = InstructionLoader::new(tmp.path().join("project"))
        .with_user_dir(tmp.path().join("user"))
        .with_settings(InstructionSettings {
            external_imports: vec![shared.clone().try_into().unwrap()],
            ..InstructionSettings::default()
        })
        .load()
        .unwrap();
    assert!(snapshot.contains(&rules));
    assert_eq!(
        snapshot
            .files
            .iter()
            .filter(|file| file.path == shared)
            .count(),
        1
    );
    assert!(
        snapshot
            .skipped
            .iter()
            .any(|skip| skip.path == rules && skip.reason.contains("authorization"))
    );
}

#[test]
fn touching_an_imported_claude_file_promotes_it_to_a_fresh_discovery_root() {
    let tmp = TempRoot::new();
    tmp.write("CLAUDE.md", "@a");
    tmp.write("a", "@b");
    tmp.write("b", "@c");
    tmp.write("c", "@sub/CLAUDE.md");
    tmp.write("sub/CLAUDE.md", "@rules");
    let rules = tmp.write("sub/rules", "Deep instructions");
    let loader = InstructionLoader::new(tmp.path());
    let mut loads = vec![loader.load_at_start(&every_file).unwrap()];
    assert!(!loads[0].snapshot.contains(&rules));
    let fresh = reach(&loader, "sub/file.rs", &loads).unwrap();
    assert_eq!(paths(&fresh.snapshot), [rules]);
    loads.push(fresh);
    assert_eq!(reach(&loader, "sub/again.rs", &loads), None);
}

#[cfg(unix)]
#[test]
fn aliased_user_and_project_discovery_roots_keep_both_scopes_and_order() {
    use std::os::unix::fs::symlink;
    let tmp = TempRoot::new();
    tmp.mkdir("user");
    let direct = tmp.write("project/CLAUDE.md", "@rules.md");
    let agents = tmp.write("project/AGENTS.md", "Project defaults.");
    let rules = tmp.write("project/rules.md", "Project rules.");
    let alias = tmp.path().join("user/CLAUDE.md");
    symlink(direct, &alias).unwrap();
    let snapshot = InstructionLoader::new(tmp.path().join("project"))
        .with_user_dir(tmp.path().join("user"))
        .load()
        .unwrap();
    assert_eq!(paths(&snapshot), [alias, agents, rules.clone()]);
    assert!(
        snapshot
            .skipped
            .iter()
            .any(|s| s.path == rules && s.reason.contains("authorization"))
    );
}

#[cfg(unix)]
#[test]
fn a_new_claude_alias_can_expand_previously_loaded_agents_content() {
    use std::os::unix::fs::symlink;
    let tmp = TempRoot::new();
    let old = tmp.write("AGENTS.md", "@rules.md");
    let rules = tmp.write("rules.md", "Instructions behind a new alias.");
    tmp.mkdir("sub");
    symlink(old, tmp.path().join("sub/CLAUDE.md")).unwrap();
    let loader = InstructionLoader::new(tmp.path());
    let mut loads = vec![loader.load_at_start(&every_file).unwrap()];
    assert_eq!(loads[0].snapshot.skipped, vec![]);
    assert!(!loads[0].snapshot.contains(&rules));
    let fresh = reach(&loader, "sub/touched.rs", &loads).unwrap();
    assert_eq!(paths(&fresh.snapshot), [rules]);
    loads.push(fresh);
    assert_eq!(reach(&loader, "sub/second.rs", &loads), None);
}

#[test]
fn compatibility_resources_respect_source_toggles_project_boundaries_and_file_types() {
    use verona_instructions::{
        SearchPlan,
        layouts::{Harness, HarnessHomes, HarnessSources, LayoutKind},
    };
    let tmp = TempRoot::new();
    tmp.mkdir("repo/.git");
    let cwd = tmp.mkdir("repo/sub");
    let home = tmp.mkdir("home");
    let claude = tmp.write("repo/.claude/CLAUDE.md", "project");
    let global = tmp.write("home/.codex/AGENTS.md", "user");
    let user_config = tmp.write("home/.codex/config.toml", "[mcp_servers]");
    let mcp = tmp.write("repo/.mcp.json", "{}");
    tmp.write("repo/sub/.mcp.json", "not the checkout root");
    tmp.write("repo/.verona/config.toml", "native project settings");
    tmp.write("home/.config/verona/config.toml", "native user settings");
    let config = tmp.write("repo/sub/.codex/config.toml", "[mcp_servers]");
    let hidden = tmp.write("repo/sub/leaf/.codex/config.toml", "outside cwd");
    let personal = tmp.mkdir("home/.agents/skills");
    let shared = tmp.mkdir("repo/.agents/skills");
    let broken = tmp.write("repo/sub/.agents/skills", "wrong file type");
    let claude_skills = tmp.mkdir("repo/.claude/skills");
    let plan = SearchPlan::new(&cwd, None, None).unwrap();
    let homes = HarnessHomes::under(home);
    let report = plan.harness_layouts(
        &homes,
        HarnessSources {
            claude: false,
            ..Default::default()
        },
    );
    assert_eq!(
        report
            .paths
            .iter()
            .filter(|item| item.kind == LayoutKind::McpConfig)
            .map(|item| (item.source, item.scope, &item.path))
            .collect::<Vec<_>>(),
        [
            (Harness::Codex, InstructionScope::User, &user_config),
            (Harness::Claude, InstructionScope::Project, &mcp),
            (Harness::Codex, InstructionScope::Project, &config),
        ]
    );
    for path in [mcp, claude.clone(), claude_skills.clone()] {
        assert!(
            report
                .paths
                .iter()
                .any(|r| r.path == path && !r.enabled && r.source == Harness::Claude)
        );
    }
    assert!(report.paths.iter().any(|r| r.path == global
        && r.scope == InstructionScope::User
        && r.kind == LayoutKind::Instruction));
    assert!(
        report
            .paths
            .iter()
            .any(|r| r.path == config && r.enabled && r.kind == LayoutKind::McpConfig)
    );
    assert!(!report.paths.iter().any(|r| r.path == hidden));
    assert!(
        report
            .paths
            .iter()
            .any(|r| r.path == broken && r.error.is_some())
    );
    assert_eq!(
        report.skill_dirs().map(|r| &r.path).collect::<Vec<_>>(),
        [&personal, &shared]
    );
    let all = plan.harness_layouts(&homes, HarnessSources::default());
    assert_eq!(
        all.skill_dirs().map(|r| &r.path).collect::<Vec<_>>(),
        [&personal, &shared, &claude_skills]
    );
}

#[test]
fn override_selection_user_import_roots_and_disabled_sources_apply_to_initial_and_nested_loads() {
    use verona_instructions::{
        imports::InstructionSettings,
        layouts::{HarnessHomes, HarnessSources},
    };
    let tmp = TempRoot::new();
    let root = tmp.mkdir("repo/.git").parent().unwrap().to_owned();
    let home = tmp.mkdir("home");
    let global = tmp.write("home/.codex/AGENTS.md", "personal baseline");
    tmp.write("home/.codex/AGENTS.override.md", "  \n\t");
    let user = tmp.write("home/.claude/CLAUDE.md", "@rules.md @../outside.md");
    let local_rule = tmp.write("home/.claude/rules.md", "personal rule");
    tmp.write("home/outside.md", "outside the personal layout");
    let ordinary = tmp.write("repo/AGENTS.md", "ordinary");
    let override_path = tmp.write("repo/AGENTS.override.md", "override");
    let nested = tmp.write("repo/sub/.claude/CLAUDE.md", "@notes.md");
    let note = tmp.write("repo/sub/.claude/notes.md", "nested note");
    let loader = InstructionLoader::new(&root).with_harness_homes(HarnessHomes::under(&home));
    let start = [loader.load_at_start(&every_file).unwrap()];
    let snapshot = &start[0].snapshot;
    for file in [&global, &user, &local_rule, &override_path] {
        assert!(snapshot.contains(file), "{file:?}");
    }
    assert!(!snapshot.contains(&ordinary));
    assert!(!snapshot.text.contains("outside the personal layout"));
    assert!(
        snapshot
            .skipped
            .iter()
            .any(|skipped| skipped.path.ends_with("outside.md"))
    );
    let later = reach(&loader, root.join("sub/next.txt"), &start).unwrap();
    assert_eq!(paths(&later.snapshot), [nested, note]);
    let loader = loader.with_settings(InstructionSettings {
        sources: HarnessSources {
            claude: false,
            codex: false,
            agents: true,
        },
        ..Default::default()
    });
    let start = [loader.load_at_start(&every_file).unwrap()];
    assert_eq!(paths(&start[0].snapshot), [ordinary]);
    assert_eq!(reach(&loader, root.join("sub/next.txt"), &start), None);
}

#[cfg(unix)]
#[test]
fn an_override_that_cannot_be_used_is_reported_and_agents_md_stays_unused() {
    use verona_instructions::{
        imports::InstructionSettings,
        layouts::{HarnessHomes, HarnessSources},
    };
    let mut targets = vec![
        ("missing", Some("dangling symbolic link")),
        (".", Some("not a regular file")),
        // The link itself.
        ("AGENTS.override.md", None),
    ];
    if cfg!(target_os = "linux") {
        // A regular file that opens but cannot be read, even by root.
        targets.push(("/proc/self/mem", None));
    }
    let places = [
        ("home/.codex", InstructionScope::User),
        ("repo", InstructionScope::Project),
    ];
    for (target, reason) in targets {
        for (dir, scope) in places {
            let tmp = TempRoot::new();
            let repo = tmp.mkdir("repo");
            let ordinary = tmp.write(&format!("{dir}/AGENTS.md"), "replaced rules");
            let path = tmp.path().join(dir).join("AGENTS.override.md");
            std::os::unix::fs::symlink(target, &path).unwrap();
            let error = fs::read(&path).unwrap_err().to_string();
            let loader = InstructionLoader::new(repo)
                .with_harness_homes(HarnessHomes::under(tmp.path().join("home")));
            let snapshot = loader.load().unwrap();
            let skipped = SkippedFile {
                path,
                scope,
                reason: reason.map_or(error, str::to_owned),
            };
            assert_eq!(snapshot.skipped, [skipped], "{target}");
            assert!(snapshot.is_empty(), "{target}: {:?}", snapshot.files);

            // With the Codex layout off, the override does not count and the
            // user's Codex directory is not read.
            let sources = HarnessSources {
                codex: false,
                ..Default::default()
            };
            let settings = InstructionSettings {
                sources,
                ..Default::default()
            };
            let snapshot = loader.with_settings(settings).load().unwrap();
            assert_eq!(snapshot.skipped, [], "{target}");
            let project = scope == InstructionScope::Project;
            assert_eq!(snapshot.contains(&ordinary), project, "{target}");
        }
    }
}

#[test]
fn every_combination_of_layout_switches_preserves_other_sources() {
    use verona_instructions::{imports::InstructionSettings, layouts::HarnessSources};
    let tmp = TempRoot::new();
    let base = tmp.write("AGENTS.md", "ordinary rules");
    let override_file = tmp.write("AGENTS.override.md", "Codex rules");
    let claude_file = tmp.write(".claude/CLAUDE.md", "Claude rules");
    let claude_skills = tmp.mkdir(".claude/skills");
    let agent_skills = tmp.mkdir(".agents/skills");
    let codex_skills = tmp.mkdir(".codex/skills");
    for mask in 0..8 {
        let sources = HarnessSources {
            claude: mask & 1 != 0,
            codex: mask & 2 != 0,
            agents: mask & 4 != 0,
        };
        let loader = InstructionLoader::new(tmp.path()).with_settings(InstructionSettings {
            sources,
            ..Default::default()
        });
        let files = loader.load().unwrap();
        assert_eq!(files.contains(&base), !sources.codex);
        assert_eq!(files.contains(&override_file), sources.codex);
        assert_eq!(files.contains(&claude_file), sources.claude);
        let paths = loader.harness_layouts().unwrap();
        let skills = paths.skill_dirs().map(|s| &s.path).collect::<Vec<_>>();
        assert_eq!(skills.contains(&&claude_skills), sources.claude);
        assert_eq!(skills.contains(&&codex_skills), sources.codex);
        assert_eq!(skills.contains(&&agent_skills), sources.agents);
    }
}

#[test]
fn an_already_loaded_hidden_instruction_still_allows_a_new_parent_instruction() {
    let tmp = TempRoot::new();
    tmp.mkdir(".git");
    tmp.write("sub/.claude/CLAUDE.md", "sub rules");
    let loader = InstructionLoader::new(tmp.path().join("sub"));
    let start = [loader.load_at_start(&every_file).unwrap()];
    let new = tmp.write("AGENTS.md", "new parent rules");
    let fresh = reach(&loader, "next.rs", &start).unwrap();
    assert_eq!(paths(&fresh.snapshot), [new]);
}

#[test]
fn harness_directory_overrides_move_only_their_own_directories() {
    use verona_instructions::layouts::HarnessHomes;
    let home = PathBuf::from("/home/ada");
    let claude = PathBuf::from("/opt/claude");
    let codex = PathBuf::from("/opt/codex");
    assert_eq!(
        HarnessHomes::under(&home)
            .with_claude_dir(&claude)
            .with_codex_dir(&codex),
        HarnessHomes {
            home: Some(home.clone()),
            claude: Some(claude.clone()),
            claude_state: Some(claude.join(".claude.json")),
            codex: Some(codex.clone()),
        }
    );
    assert_eq!(
        HarnessHomes::default().with_codex_dir(&codex),
        HarnessHomes {
            codex: Some(codex),
            ..HarnessHomes::default()
        }
    );
}
