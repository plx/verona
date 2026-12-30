//! Post-edit diagnostics tell a failed collection from a file that expects no
//! report (#830).

#![cfg(test)]

mod spelling;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use spelling::{NAME, SPELLINGS};
use tempfile::TempDir;
use verona_lsp::diagnostics::{CollectionError, EditDiagnostics};
use verona_lsp::registry::Registry;
use verona_testkit::checkout::python;
use verona_types::Millis;

fn server() -> String {
    verona_testkit::package_path!("tests/server.py")
}
const MISSING: &str = "verona-test-missing-language-server";
const OVER_LIMIT: usize = 2 * 1024 * 1024 + 1;

fn workspace() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("create workspace");
    let root = dir.path().canonicalize().expect("resolve workspace");
    (dir, root)
}

/// The test process's `PATH`, which the host would pass to the registry.
#[expect(
    clippy::disallowed_methods,
    reason = "the test passes its own PATH to the registry, as the host passes its snapshot's"
)]
fn host_path() -> Vec<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect()
}

fn feedback(root: &Path, command: &str, args: &[&str], timeout_ms: u64) -> EditDiagnostics {
    let definitions = serde_json::from_value(json!({
        "fixture": {"command": command, "args": args, "languages": {"fixture": ["diag"]}}
    }))
    .expect("decode fixture server definition");
    let registry = Registry::new(definitions)
        .expect("index fixture language")
        .with_search_path(host_path());
    let mut settings = registry.diagnostics();
    settings.quiet_ms = Millis::new(10).expect("in range");
    settings.timeout_ms = Millis::new(timeout_ms).expect("nonzero deadline");
    EditDiagnostics::new(registry.with_diagnostics(settings), [root.to_owned()])
        .expect("valid workspace")
}

#[tokio::test]
async fn unhandled_irregular_oversized_and_non_utf8_files_expect_no_report() {
    let (_dir, root) = workspace();
    // Starting this server fails, so `Ok(None)` also shows that none was started.
    let mut feedback = feedback(&root, MISSING, &[], 5000);
    let notes = root.join("notes.txt");
    fs::write(&notes, "plain text\n").unwrap();
    let large = root.join("large.diag");
    fs::write(&large, vec![b'a'; OVER_LIMIT]).unwrap();
    let folder = root.join("folder.diag");
    fs::create_dir(&folder).unwrap();
    let not_utf8 = root.join("not-utf8.diag");
    fs::write(&not_utf8, b"plain \xff text\n").unwrap();
    for path in [notes, large, folder, not_utf8] {
        let observed = feedback.before(path.clone()).await;
        assert!(
            matches!(observed, Ok(None)),
            "{}: {observed:?}",
            path.display()
        );
    }

    // An edit that makes the file too large, or that removes it, leaves
    // nothing to report afterwards.
    let grown = root.join("grown.diag");
    let baseline = feedback
        .before(grown.clone())
        .await
        .unwrap()
        .expect("a new file starts with an empty baseline");
    fs::write(&grown, vec![b'a'; OVER_LIMIT]).unwrap();
    let observed = feedback.after(baseline).await;
    assert!(matches!(observed, Ok(None)), "{observed:?}");
    let removed = root.join("removed.diag");
    let baseline = feedback
        .before(removed)
        .await
        .unwrap()
        .expect("a new file starts with an empty baseline");
    let observed = feedback.after(baseline).await;
    assert!(matches!(observed, Ok(None)), "{observed:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_that_cannot_be_resolved_is_a_failure_and_not_a_file_without_a_server() {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;
    use verona_lsp::manager::ManagerError;
    use verona_permissions::paths::PathViolation;

    let (_dir, root) = workspace();
    let mut feedback = feedback(&root, MISSING, &[], 5000);
    let parent = root.join("folder");
    let file = parent.join("file.diag");
    let mut expect = async |kind| {
        let error = feedback.before(file.clone()).await.unwrap_err();
        assert!(
            matches!(
                &error,
                CollectionError::Route(ManagerError::Path(PathViolation::Unresolvable {
                    source, ..
                })) if source.kind() == kind
            ),
            "{error:?}"
        );
        assert!(std::error::Error::source(&error).is_some());
    };
    fs::write(&parent, "a regular file").unwrap();
    expect(ErrorKind::NotADirectory).await;

    fs::remove_file(&parent).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::write(&file, "fine\n").unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
    // Root can search any directory.
    if fs::metadata(&file).is_err() {
        expect(ErrorKind::PermissionDenied).await;
    }
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn a_new_file_at_the_limit_reaches_the_server_in_full() {
    let (_dir, root) = workspace();
    let mut feedback = feedback(&root, &python(), &[&server(), "--edit-diagnostics"], 5000);
    let file = root.join("created.diag");
    let baseline = feedback.before(file.clone()).await.unwrap().unwrap();
    let end = "\nbad_type";
    let text = " ".repeat(OVER_LIMIT - 1 - end.len()) + end;
    fs::write(file, text).unwrap();
    let report = feedback
        .after(baseline)
        .await
        .unwrap()
        .expect("settled report");
    assert_eq!(report.messages, ["2:1 error: type mismatch in edited file"]);
}

#[tokio::test]
async fn a_failed_metadata_lookup_after_an_edit_keeps_the_io_error() {
    let (_dir, root) = workspace();
    let mut feedback = feedback(&root, MISSING, &[], 5000);
    let parent = root.join("folder");
    fs::create_dir(&parent).unwrap();
    let baseline = feedback
        .before(parent.join("file.diag"))
        .await
        .unwrap()
        .unwrap();
    fs::remove_dir(&parent).unwrap();
    fs::write(parent, "now a regular file").unwrap();
    let error = feedback.after(baseline).await.expect_err("metadata failed");
    assert!(matches!(error, CollectionError::Metadata(_)));
    assert!(std::error::Error::source(&error).is_some());
}

#[tokio::test]
async fn a_server_that_cannot_start_or_initialize_fails_to_synchronize() {
    let (_dir, root) = workspace();
    let file = root.join("main.diag");
    fs::write(&file, "fine\n").unwrap();
    let exits = ["-c", "import sys; sys.exit(3)"];
    let python = python();
    for (case, command, args) in [
        ("missing", MISSING, &[][..]),
        ("exits", python.as_str(), &exits[..]),
    ] {
        let mut feedback = feedback(&root, command, args, 5000);
        let error = feedback
            .before(file.clone())
            .await
            .expect_err("a baseline needs the server");
        assert!(
            matches!(error, CollectionError::Synchronize(_)),
            "{error:?}"
        );
        assert!(std::error::Error::source(&error).is_some(), "{error:?}");

        let created = root.join(format!("created-{case}.diag"));
        let baseline = feedback
            .before(created.clone())
            .await
            .unwrap()
            .expect("a new file starts with an empty baseline");
        fs::write(&created, "fine\n").unwrap();
        let error = feedback
            .after(baseline)
            .await
            .expect_err("the edited file needs the server");
        assert!(
            matches!(error, CollectionError::Synchronize(_)),
            "{error:?}"
        );
    }
    let mut feedback = feedback(&root, MISSING, &[], 5000);
    let error = feedback.before(file).await.unwrap_err();
    assert_eq!(
        format!("{error}: {}", std::error::Error::source(&error).unwrap()),
        format!(
            "could not synchronize the document with its language server: \
             language server executable not found: {MISSING}"
        )
    );
}

#[tokio::test]
async fn a_server_that_never_publishes_fails_instead_of_reporting_nothing() {
    let (_dir, root) = workspace();
    let mut feedback = feedback(&root, &python(), &[&server(), "--never-publish"], 1000);
    let file = root.join("main.diag");
    let baseline = feedback
        .before(file.clone())
        .await
        .unwrap()
        .expect("a new file starts with an empty baseline");
    fs::write(&file, "bad_type x\n").unwrap();
    let error = feedback
        .after(baseline)
        .await
        .expect_err("no publication after the edit");
    assert!(
        matches!(
            error,
            CollectionError::Timeout(_) | CollectionError::Wait(_)
        ),
        "{error:?}"
    );
    let error = feedback
        .before(file)
        .await
        .expect_err("no publication for the baseline");
    assert!(
        matches!(
            error,
            CollectionError::Timeout(_) | CollectionError::Wait(_)
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_diagnostic_at_eof_displays_the_same_end_as_a_symbol_preview() {
    let (_dir, root) = workspace();
    let mut feedback = feedback(&root, &python(), &[&server(), "--eof-diagnostic"], 5000);
    for (name, text, end) in [
        ("mixed", "🚩 def greet\r\nbody\rheading\n🍵 target", "4:10"),
        ("crlf", "end\r\n", "2:1"),
        ("cr", "end\r", "2:1"),
        ("lf", "end\n", "2:1"),
        ("empty", "", "1:1"),
        ("separator", "x\u{2028}🍵", "1:5"),
    ] {
        let file = root.join(format!("{name}.diag"));
        let baseline = feedback.before(file.clone()).await.unwrap().unwrap();
        fs::write(file, text).unwrap();
        let report = feedback.after(baseline).await.unwrap().unwrap();
        assert_eq!(report.messages, [format!("{end} error: at EOF")], "{name}");
    }
}

#[tokio::test]
async fn the_same_fixture_reports_new_diagnostics_when_it_publishes() {
    let (_dir, root) = workspace();
    let mut feedback = feedback(&root, &python(), &[&server(), "--edit-diagnostics"], 5000);
    let file = root.join("main.diag");
    fs::write(&file, "fine\n").unwrap();
    let baseline = feedback
        .before(file.clone())
        .await
        .unwrap()
        .expect("settled baseline");
    fs::write(&file, "fine\nbad_type x\n").unwrap();
    let report = feedback
        .after(baseline)
        .await
        .unwrap()
        .expect("settled report");
    assert_eq!(report.messages, ["2:1 error: type mismatch in edited file"]);
    assert_eq!(report.omitted, 0);
}

/// A URI may not hold some characters of this path, and servers differ in what
/// they encode (#1433, #1448).
#[tokio::test]
async fn a_path_with_special_characters_gets_its_diagnostics_in_every_spelling() {
    for spelling in SPELLINGS {
        let (_dir, root) = workspace();
        let server = server();
        let args = [&[server.as_str(), "--edit-diagnostics"], spelling].concat();
        let mut feedback = feedback(&root, &python(), &args, 5000);
        let folder = root.join(NAME);
        fs::create_dir(&folder).unwrap();
        let file = folder.join(format!("{NAME}.diag"));
        fs::write(&file, "bad_type old\n").unwrap();
        let baseline = feedback.before(file.clone()).await.unwrap();
        let baseline = baseline.expect("settled baseline");
        fs::write(&file, "bad_type old\nbad_type new\n").unwrap();
        let report = feedback.after(baseline).await.unwrap();
        let report = report.expect("settled report");
        assert_eq!(report.path, file);
        assert_eq!(
            report.messages,
            ["2:1 error: type mismatch in edited file"],
            "{spelling:?}"
        );
    }
}
