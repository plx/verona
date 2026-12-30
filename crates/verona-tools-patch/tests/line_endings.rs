//! The edit and patch tools write an inserted line in the same line ending
//! (#746).

#![cfg(test)]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::json;
use tempfile::tempdir;
use verona_exec::{env::Environment, local::LocalEnvironment};
use verona_tools::{
    context::{EnvironmentHandle, ToolContext, test_operation_id},
    tool::Tool,
};
use verona_tools_fs::{
    edit::{Edit, apply_edits},
    state::{FileSnapshot, FileStateTracker, ReadRange},
    text::decode,
};
use verona_tools_patch::tool::{PatchAccess, PatchTool};

/// Inserts a line before `beta`, the way Edit does: line breaks in the new
/// text take the ending that `decode` chose for the file.
fn edit(original: &str) -> String {
    let decoded = decode(original.as_bytes()).expect("ASCII text decodes");
    apply_edits(
        &decoded.text,
        decoded.format.line_ending,
        &[Edit::new("beta", "inserted\nbeta")],
    )
    .expect("the edit applies")
    .text
}

/// Inserts the same line between `alpha` and `beta` with the patch tool and
/// returns the file it wrote.
async fn patch(original: &str) -> String {
    let dir = tempdir().expect("temporary directory");
    let env = LocalEnvironment::new(dir.path()).expect("local environment");
    let path = env.resolve(Path::new("file.txt")).expect("resolve file");
    env.write_atomic(&path, original.as_bytes())
        .await
        .expect("write file");
    let files = Arc::new(FileStateTracker::new());
    let modified = env.metadata(&path).await.expect("file metadata").modified;
    files.record_read(
        &path,
        FileSnapshot::new(original.as_bytes(), modified),
        ReadRange::Full,
    );
    let physical = env
        .physical_path(&path)
        .await
        .expect("physical path")
        .into_path_buf();
    let access = PatchAccess::new(
        Arc::new(env),
        BTreeMap::from([(PathBuf::from("file.txt"), physical.clone())]),
    );
    let ctx =
        ToolContext::new(test_operation_id(1)).with_environment(EnvironmentHandle::new(access));
    let result = PatchTool::new(files)
        .call(
            &ctx,
            json!({"patch": "*** Begin Patch\n*** Update File: file.txt\n@@\n alpha\n+inserted\n beta\n*** End Patch"}),
        )
        .await
        .expect("the patch tool runs");
    assert!(!result.is_error, "{original:?}: {:?}", result.content);
    fs::read_to_string(physical).expect("read patched file")
}

/// The inserted line and its ending, which both tools place right after
/// `before`.
fn inserted_line<'a>(output: &'a str, before: &str) -> &'a str {
    let rest = output
        .strip_prefix(before)
        .expect("the lines before the insertion are kept");
    let end = rest
        .find(['\r', '\n'])
        .expect("the inserted line has an ending");
    let ending = if rest[end..].starts_with("\r\n") {
        2
    } else {
        1
    };
    &rest[..end + ending]
}

#[tokio::test]
async fn edit_and_patch_insert_the_same_line_ending() {
    // (lines before the insertion, lines after it, expected ending)
    let cases = [
        ("alpha\r\n", "beta\ngamma\n", "\n"),
        ("alpha\n", "beta\r\ngamma\r\n", "\r\n"),
        // A tie goes to `\n`.
        ("alpha\r\n", "beta\n", "\n"),
        ("alpha\r", "beta\rgamma\r", "\r"),
    ];
    for (before, after, ending) in cases {
        let original = format!("{before}{after}");
        let edited = edit(&original);
        let patched = patch(&original).await;
        assert_eq!(
            inserted_line(&edited, before),
            inserted_line(&patched, before),
            "{original:?}"
        );
        assert_eq!(
            inserted_line(&patched, before),
            format!("inserted{ending}"),
            "{original:?}"
        );
        assert_eq!(edited, patched, "{original:?}");
    }
}
