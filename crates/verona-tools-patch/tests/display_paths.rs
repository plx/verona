//! The patch tool names a file in a refusal as the other file tools do, by its
//! display path (#1195).

#![cfg(test)]

use std::{path::Path, sync::Arc};

use serde_json::json;
use tempfile::{TempDir, tempdir};
use verona_exec::{env::Environment, local::LocalEnvironment};
use verona_tools::{
    context::{EnvironmentHandle, ToolContext, test_operation_id},
    tool::Tool,
};
use verona_tools_fs::{
    edit::EditTool,
    state::{FileSnapshot, FileStateTracker, ReadRange},
};
use verona_tools_patch::Patch;

const UPDATE: &str = "*** Update File: src/lib.rs\n@@\n-one\n+two";

struct Workspace {
    dir: TempDir,
    env: Arc<dyn Environment>,
    files: Arc<FileStateTracker>,
}

impl Workspace {
    /// A workspace with the file `src/lib.rs`, which has not been read.
    fn new() -> Self {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "one\n").unwrap();
        let env = Arc::new(LocalEnvironment::new(dir.path()).unwrap());
        let files = Arc::new(FileStateTracker::new());
        Self { dir, env, files }
    }

    /// Records a read of `name` that returned `one`.
    fn record_read(&self, name: &str) {
        let path = self.env.resolve(Path::new(name)).unwrap();
        let seen = FileSnapshot::new(b"one\n", None);
        self.files.record_read(&path, seen, ReadRange::Full);
    }

    /// The message of a patch that fails.
    async fn refusal(&self, body: &str) -> String {
        Patch::parse(&format!("*** Begin Patch\n{body}\n*** End Patch"))
            .unwrap()
            .apply(self.env.as_ref(), &self.files, |_, _| true)
            .await
            .unwrap_err()
            .message
    }

    /// Checks what the patch tool and the edit tool say about `src/lib.rs`.
    async fn both_say(&self, expected: &str) {
        assert_eq!(self.refusal(UPDATE).await, expected);
        let ctx = ToolContext::new(test_operation_id(1))
            .with_environment(EnvironmentHandle::new(Arc::clone(&self.env)));
        let args = json!({"path": "src/lib.rs", "old_string": "one", "new_string": "two"});
        let edit = EditTool::new(Arc::clone(&self.files));
        let error = edit.call(&ctx, args).await.unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}

#[tokio::test]
async fn a_stale_file_is_refused_in_the_edit_tools_words() {
    let ws = Workspace::new();
    let file = ws.dir.path().join("src/lib.rs");
    ws.both_say("src/lib.rs has not been read yet. Read it before changing it.")
        .await;
    ws.record_read("src/lib.rs");
    std::fs::write(&file, "three\n").unwrap();
    ws.both_say(
        "src/lib.rs has changed since it was last read, by the user or another process. Read it \
         again before changing it.",
    )
    .await;
    std::fs::remove_file(&file).unwrap();
    ws.both_say("src/lib.rs was deleted after it was last read.")
        .await;
}

/// The check of a file below a path that an earlier hunk removes.
#[tokio::test]
async fn a_deleted_file_below_a_removed_path_has_its_display_path() {
    let ws = Workspace::new();
    ws.record_read("src/lib.rs");
    ws.record_read("src/lib.rs/mod.rs");
    let patch = "*** Delete File: src/lib.rs\n*** Add File: src/lib.rs/mod.rs\n+one";
    assert_eq!(
        ws.refusal(patch).await,
        "src/lib.rs/mod.rs was deleted after it was last read."
    );
}

#[tokio::test]
async fn an_environment_error_has_the_display_path() {
    let ws = Workspace::new();
    assert_eq!(
        ws.refusal("*** Add File: src/lib.rs/mod.rs\n+one").await,
        "`src/lib.rs/mod.rs` is not a directory"
    );
    #[cfg(unix)]
    {
        let outside = tempdir().unwrap();
        let target = outside.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(&target, ws.dir.path().join("out")).unwrap();
        assert_eq!(
            ws.refusal("*** Add File: out/new.rs\n+one").await,
            format!(
                "`out/new.rs` leads to `{}`, outside the environment's roots",
                target.join("new.rs").display()
            )
        );
    }
}
