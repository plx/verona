//! A rewind notice is for the model, so it names no file that the file tools
//! hide from it (#1374).

use verona_model::tree;
use verona_types::IgnoreFileName;

use super::*;
use crate::diagnostics::tests::{ALL_EVENTS, observe};

const LARGE: &str = "larger than sixteen bytes";

/// The text of the notice for a rewind after `change`, in a workspace that
/// `prepare` filled. `None` when there is no notice.
fn rewind(prepare: impl Fn(&Project), change: impl Fn(&Project)) -> Option<String> {
    rewind_with(PathVisibility::default(), prepare, change)
}

fn rewind_with(
    visibility: PathVisibility,
    prepare: impl Fn(&Project),
    change: impl Fn(&Project),
) -> Option<String> {
    let project = Project::new();
    prepare(&project);
    let mut host = project.files();
    host.visibility = visibility;
    let mut s = project.start();
    let cut = host.checkpoint(&mut s, None).unwrap();
    assert!(cut.workspace_ref.is_some());
    work(&mut s);
    change(&project);
    host.files_may_have_changed();
    let command = command(&s, &cut);
    host.rewind(&mut s, command).unwrap();
    let head = s.state().context.head().map(tree::Path::head_id);
    (head != Some(cut.checkpoint.after)).then(|| notice(&s))
}

fn write(project: &Project, path: &str, text: &str) {
    let path = project.root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn a_notice_leaves_out_what_an_ignore_file_hides_since_the_capture() {
    let text = rewind(
        |project| {
            write(project, "secrets/key", "before");
            write(project, "secrets/large", LARGE);
            write(project, "drawing", "before");
            write(project, "canvas", LARGE);
        },
        |project| {
            write(project, ".veronaignore", "secrets/\n");
            write(project, "drawing", "after");
        },
    )
    .unwrap();
    // The checkpoint has both files in `secrets`, and the current one neither.
    assert!(
        text.contains(r#"[\".veronaignore\",\"drawing\"]"#),
        "{text}"
    );
    assert!(text.contains(r#"not covered. [\"canvas\"]"#), "{text}");
    assert!(!text.contains("secrets"), "{text}");
}

/// A checkpoint reads only the ignore files at the root, and the file tools
/// read those in every directory.
#[test]
fn a_change_that_the_model_may_not_see_adds_no_notice() {
    let hidden = |project: &Project| {
        write(project, "sub/.veronaignore", "key\nlarge\n");
        write(project, "sub/key", "before");
        write(project, "sub/large", LARGE);
    };
    let change = |project: &Project| write(project, "sub/key", "after");
    assert_eq!(rewind(hidden, change), None);

    let text = rewind(hidden, |project| {
        change(project);
        write(project, "drawing", "after");
    })
    .unwrap();
    assert!(text.contains(r#"[\"drawing\"]"#), "{text}");
    assert!(!text.contains("skipped"), "{text}");

    // The host's filter decides, whatever the checkpoint leaves out.
    let other = IgnoreFileName::new(".other").unwrap();
    let other = PathVisibility::from_ignore_files(vec![other]);
    let text = rewind_with(other, hidden, change).unwrap();
    assert!(text.contains(r#"[\"sub/key\"]"#), "{text}");
    assert!(text.contains(r#"[\"sub/large\"]"#), "{text}");
}

#[test]
fn an_unreadable_ignore_file_makes_the_paths_unavailable() {
    let check = observe(ALL_EVENTS, "verona_core::checkpoints", "WARN");
    let text = rewind(
        |project| {
            write(project, "sub/key", "before");
            write(project, "sub/large", LARGE);
        },
        |project| {
            fs::create_dir(project.root.join("sub/.veronaignore")).unwrap();
            write(project, "sub/key", "after");
        },
    )
    .unwrap();
    for part in [
        "differs from the checkpoint. The changed paths are unavailable.",
        "not covered. The skipped paths are unavailable.",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("sub"), "{text}");
    check(
        &[json!({
            "message": "workspace paths unavailable; leaving them out of the rewind notice",
            "operation": "compare",
            "failure": "IgnoreFile",
        })],
        &["sub", "key", "large", ".veronaignore", "directory"],
    );
}

/// The file tools check every name that a path has on the way to its file.
#[cfg(unix)]
#[test]
fn a_notice_leaves_out_a_path_that_leads_to_a_hidden_file() {
    use std::os::unix::fs::symlink;

    let text = rewind(
        |project| {
            write(project, ".veronaignore", "secrets/\n");
            write(project, "secrets/key", "before");
            write(project, "moved/key", "before");
        },
        |project| {
            fs::remove_dir_all(project.root.join("moved")).unwrap();
            symlink("secrets", project.root.join("moved")).unwrap();
            symlink("loop", project.root.join("loop")).unwrap();
            symlink("drawing", project.root.join("shown")).unwrap();
        },
    )
    .unwrap();
    assert!(
        text.contains(r#"(untrusted workspace data) [\"shown\"]"#),
        "{text}"
    );
}

/// With no ignore files, the file tools check no link, so a loop hides nothing.
#[cfg(unix)]
#[test]
fn a_filter_that_hides_nothing_leaves_every_path_in_the_notice() {
    let looped = |project: &Project| {
        std::os::unix::fs::symlink("loop", project.root.join("loop")).unwrap();
    };
    let text = rewind_with(PathVisibility::everything(), |_| {}, looped).unwrap();
    assert!(text.contains(r#"[\"loop\"]"#), "{text}");
}
