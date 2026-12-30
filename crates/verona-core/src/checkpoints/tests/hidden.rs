//! A checkpoint covers what the file tools show, and nothing that they hide
//! (#1373). Both read the same ignore file and go through it in their own way.

use std::collections::BTreeSet;

use proptest::prelude::*;
use verona_exec::local::LocalEnvironment;
use verona_types::IgnoreFileName;

use super::*;

/// The names are few, so that patterns match them often. They differ in more
/// than case, because some disks take two such names for one file.
fn paths() -> impl Strategy<Value = Vec<String>> {
    let name = prop::sample::select(vec![
        "a", "ab", "b", "a.md", "b.md", "{a,b}", "{a,b}.md", "{a",
    ]);
    let path = prop::collection::vec(name, 1..=4).prop_map(|names| names.join("/"));
    prop::collection::vec(path, 1..12)
}

fn patterns() -> impl Strategy<Value = Vec<String>> {
    let name = prop::sample::select(vec![
        "a", "A", "ab", "b", "a.md", "*.md", "*.MD", "*", "**", "a*", "?", "[ab]", "a**",
        // The `ignore` crate and Git read these differently (#1475).
        "{a,b}", "{A,b}.md", "*.{md,b}", "{a", "[!\\-]*",
    ]);
    let pattern = (
        prop::sample::select(vec!["", "!"]),
        prop::sample::select(vec!["", "/"]),
        prop::collection::vec(name, 1..=3),
        prop::sample::select(vec!["", "/"]),
    )
        .prop_map(|(not, start, names, end)| format!("{not}{start}{}{end}", names.join("/")));
    prop::collection::vec(pattern, 1..6)
}

#[test]
fn a_checkpoint_and_the_file_tools_agree_on_every_path() {
    // The cases share one database, because it takes a while to make one.
    let project = Project::new();
    let database = project.dir.path().join("files");
    let store = GitCheckpoints::open(&project.root, &database).unwrap();
    let empty = store.snapshot().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    proptest!(ProptestConfig::with_cases(64), |(
        paths in paths(),
        patterns in patterns(),
        ignores_case in any::<bool>(),
    )| {
        fs::remove_dir_all(&project.root).unwrap();
        fs::create_dir(&project.root).unwrap();
        let store = store.clone().case_insensitive(ignores_case);
        let ignore_file = PathBuf::from(IgnoreFileName::default().as_str());
        let patterns = patterns.join("\n");
        fs::write(project.root.join(&ignore_file), &patterns).unwrap();
        let mut files = BTreeSet::new();
        for path in paths {
            // A name can already be taken, by a file or by a directory.
            let file = project.root.join(&path);
            if fs::create_dir_all(file.parent().unwrap()).is_ok() && !file.is_dir() {
                fs::write(file, "before").unwrap();
                files.insert(PathBuf::from(path));
            }
        }

        let env = LocalEnvironment::new(&project.root).unwrap();
        let visibility = PathVisibility::default().case_insensitive(ignores_case);
        let is_hidden = |path: &PathBuf| {
            let path = project.root.join(path);
            runtime.block_on(visibility.exclusion(&env, &path, false)).is_some()
        };
        let every = files.iter().cloned().chain([ignore_file.clone()]);
        let (hidden, mut shown): (Vec<_>, Vec<_>) = every.partition(is_hidden);
        shown.sort();
        let saved = store.snapshot().unwrap();
        prop_assert_eq!(&store.changed_paths(&empty, &saved).unwrap(), &shown);

        // Whatever a checkpoint holds, a restore leaves the hidden files alone.
        // The first one took them all, because it knew of no ignore file, and
        // its restore can stop with an error.
        let all = store.clone().with_ignore_files(Vec::new()).snapshot().unwrap();
        for file in &files {
            fs::write(project.root.join(file), "after").unwrap();
        }
        let holds = |file: &PathBuf, text: &str| {
            let text = if *file == ignore_file { &patterns } else { text };
            fs::read(project.root.join(file)).is_ok_and(|found| found == text.as_bytes())
        };
        for target in [&all, &saved, &empty] {
            let restored = store.restore(target);
            prop_assert!(restored.is_ok() || target == &all, "{restored:?}");
            for file in &hidden {
                prop_assert!(holds(file, "after"), "{file:?}");
            }
            for file in &shown {
                let as_captured = if target == &empty {
                    !project.root.join(file).exists()
                } else {
                    holds(file, "before")
                };
                prop_assert!(as_captured || restored.is_err(), "{file:?}");
            }
        }
    });
}
