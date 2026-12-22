//! The patch tool keeps a file's encoding and refuses what it cannot decode,
//! as the edit tool does (#832).

#![cfg(test)]

use std::{path::Path, sync::Arc};

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use verona_exec::{env::Environment, local::LocalEnvironment};
use verona_tools::{
    context::{EnvironmentHandle, ToolContext, test_operation_id},
    tool::Tool,
};
use verona_tools_fs::{
    edit::{EditTool, MultiEditTool},
    state::{FileSnapshot, FileStateTracker, ReadRange},
    text::{TextEncoding, TextFormat, decode},
};
use verona_tools_patch::{Patch, tool::PatchTool};

/// A temporary workspace shared by the patch and edit tools.
struct Workspace {
    _dir: TempDir,
    env: Arc<dyn Environment>,
    files: Arc<FileStateTracker>,
}

impl Workspace {
    fn new() -> Self {
        let dir = tempdir().expect("temporary directory");
        let env = LocalEnvironment::new(dir.path()).expect("local environment");
        Self {
            _dir: dir,
            env: Arc::new(env),
            files: Arc::new(FileStateTracker::new()),
        }
    }

    /// Writes a file and records a full read of it, as the read tool would.
    async fn put(&self, name: &str, bytes: &[u8]) {
        let path = self.env.resolve(Path::new(name)).expect("resolve file");
        self.env
            .write_atomic(&path, bytes)
            .await
            .expect("write file");
        let modified = self.env.metadata(&path).await.expect("metadata").modified;
        self.files
            .record_read(&path, FileSnapshot::new(bytes, modified), ReadRange::Full);
    }

    /// The file's bytes, or `None` if it does not exist.
    async fn get(&self, name: &str) -> Option<Vec<u8>> {
        let path = self.env.resolve(Path::new(name)).expect("resolve file");
        match self.env.read(&path).await {
            Ok(bytes) => Some(bytes),
            Err(error) if error.is_not_found() => None,
            Err(error) => panic!("reading {name}: {error}"),
        }
    }

    /// Applies one patch, returning its failure message if it fails.
    async fn patch(&self, body: &str) -> Result<(), String> {
        Patch::parse(&format!("*** Begin Patch\n{body}\n*** End Patch"))
            .expect("well-formed test patch")
            .apply(self.env.as_ref(), &self.files, |_, _| true)
            .await
            .map(drop)
            .map_err(|failure| failure.message)
    }

    /// Calls the edit tool, returning its error message if it fails.
    async fn edit(&self, args: Value) -> Result<(), String> {
        let ctx = ToolContext::new(test_operation_id(1))
            .with_environment(EnvironmentHandle::new(Arc::clone(&self.env)));
        let result = EditTool::new(Arc::clone(&self.files))
            .call(&ctx, args)
            .await
            .map_err(|error| error.to_string())?;
        assert!(!result.is_error, "{:?}", result.content);
        Ok(())
    }
}

fn format(encoding: &str, bom: bool) -> TextFormat {
    TextFormat {
        encoding: TextEncoding::for_label(encoding).expect("known encoding"),
        bom,
        ..TextFormat::default()
    }
}

/// `original` with its one occurrence of `old` replaced by `new`.
fn splice(original: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let starts: Vec<usize> = original
        .windows(old.len())
        .enumerate()
        .filter_map(|(at, window)| (window == old).then_some(at))
        .collect();
    assert_eq!(starts.len(), 1, "the changed line occurs once");
    let at = starts[0];
    [&original[..at], new, &original[at + old.len()..]].concat()
}

/// A file in one encoding, and the line a patch replaces after a context line.
struct Case {
    name: &'static str,
    format: TextFormat,
    text: &'static str,
    context: &'static str,
    old: &'static str,
    new: &'static str,
}

#[test]
fn the_description_promises_what_the_edit_tools_do() {
    let files = Arc::new(FileStateTracker::new());
    let tools: [&dyn Tool; 3] = [
        &PatchTool::new(Arc::clone(&files)),
        &EditTool::new(Arc::clone(&files)),
        &MultiEditTool::new(files),
    ];
    for tool in tools {
        assert!(
            tool.description()
                .contains("file keeps its encoding and line endings."),
            "{}: {}",
            tool.name(),
            tool.description()
        );
    }
}

#[tokio::test]
async fn an_update_keeps_the_encoding_and_every_unchanged_byte() {
    let cases = [
        // The `\n` after `legacy = yes` stays, although `\r\n` is the most
        // common ending.
        Case {
            name: "app.ini",
            format: format("UTF-16LE", true),
            text: "[settings]\r\nname = wörld\r\nlegacy = yes\nmode = fast\r\n",
            context: "[settings]",
            old: "name = wörld",
            new: "name = 世界",
        },
        // The context line is the first line, right after the byte order mark.
        Case {
            name: "table.csv",
            format: format("UTF-8", true),
            text: "name,value\r\nx,1\r\ny,2\r\n",
            context: "name,value",
            old: "x,1",
            new: "x,3",
        },
        Case {
            name: "settings.txt",
            format: format("Shift_JIS", false),
            text: "# 設定ファイル\n名前 = 山田太郎\n言語 = 日本語\n説明 = これは日本語で書かれた設定ファイルです。\n",
            context: "# 設定ファイル",
            old: "名前 = 山田太郎",
            new: "名前 = 鈴木花子",
        },
    ];
    for case in cases {
        let original = case.format.encode_verbatim(case.text).expect("encode file");
        let detected = decode(&original).expect("the file decodes");
        assert_eq!(
            (detected.format.encoding, detected.format.bom),
            (case.format.encoding, case.format.bom),
            "{} is detected as written",
            case.name
        );
        assert!(!detected.lossy, "{} decodes exactly", case.name);
        let ws = Workspace::new();
        ws.put(case.name, &original).await;
        ws.patch(&format!(
            "*** Update File: {}\n@@\n {}\n-{}\n+{}",
            case.name, case.context, case.old, case.new
        ))
        .await
        .unwrap_or_else(|message| panic!("{}: {message}", case.name));

        let line = TextFormat {
            bom: false,
            ..case.format
        };
        let expected = splice(
            &original,
            &line.encode_verbatim(case.old).expect("encode old line"),
            &line.encode_verbatim(case.new).expect("encode new line"),
        );
        let patched = ws.get(case.name).await.expect("patched file");
        assert_eq!(patched, expected, "{}", case.name);
        if case.format.bom {
            assert!(
                patched.starts_with(case.format.encoding.bom()),
                "{} keeps its byte order mark",
                case.name
            );
        }
    }
}

#[tokio::test]
async fn a_move_keeps_the_source_encoding() {
    let utf16 = format("UTF-16LE", true);
    let ws = Workspace::new();
    ws.put(
        "old.ini",
        &utf16
            .encode_verbatim("[settings]\r\nname = wörld\r\n")
            .expect("encode file"),
    )
    .await;
    ws.patch("*** Update File: old.ini\n*** Move to: new.ini\n@@\n [settings]\n-name = wörld\n+name = 世界")
        .await
        .expect("the patch applies");
    assert_eq!(ws.get("old.ini").await, None);
    assert_eq!(
        ws.get("new.ini").await,
        Some(
            utf16
                .encode_verbatim("[settings]\r\nname = 世界\r\n")
                .expect("encode file")
        )
    );
}

#[tokio::test]
async fn an_added_file_is_utf8() {
    let ws = Workspace::new();
    ws.patch("*** Add File: new.txt\n+名前 = 世界\n+言語 = 日本語")
        .await
        .expect("the patch applies");
    assert_eq!(
        ws.get("new.txt").await,
        Some("名前 = 世界\n言語 = 日本語\n".as_bytes().to_vec())
    );
}

#[tokio::test]
async fn files_edit_cannot_decode_are_refused_with_its_message() {
    let mut lossy = "naïve café résumé, déjà vu, coöperate, smörgåsbord\n"
        .repeat(4)
        .into_bytes();
    lossy.push(0x80);
    let cases: [(&str, &[u8], &str); 3] = [
        (
            "image.png",
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01",
            "image.png is a binary file (image/png), so it cannot be edited as text.",
        ),
        (
            "wide.txt",
            b"\xFF\xFE\x00\x00P\x00\x00\x00N\x00\x00\x00G\x00\x00\x00\n\x00\x00\x00",
            "wide.txt is encoded as UTF-32LE, which the edit tools cannot write.",
        ),
        (
            "lossy.txt",
            &lossy,
            "lossy.txt has bytes that are not valid UTF-8, and editing it as text would change them. Change it another way, such as with a shell command.",
        ),
    ];
    for (name, bytes, message) in cases {
        let ws = Workspace::new();
        ws.put(name, bytes).await;
        let refused = ws
            .patch(&format!("*** Update File: {name}\n@@\n-PNG\n+GIF"))
            .await
            .expect_err("the patch is refused");
        assert_eq!(refused, message);
        assert_eq!(ws.get(name).await.as_deref(), Some(bytes), "{name}");
        let edit = ws
            .edit(json!({"path": name, "old_string": "PNG", "new_string": "GIF"}))
            .await
            .expect_err("the edit is refused");
        assert_eq!(refused, edit, "{name}");
    }
}

#[tokio::test]
async fn text_the_encoding_cannot_hold_is_refused_with_the_edit_message() {
    let windows_1252 = format("windows-1252", false);
    let original = windows_1252
        .encode_verbatim("Déjà vu: the café served crème brûlée to a naïve fiancée.\nmenu\n")
        .expect("encode file");
    assert_eq!(
        decode(&original).expect("the file decodes").format.encoding,
        windows_1252.encoding
    );
    let ws = Workspace::new();
    ws.put("menu.txt", &original).await;
    let refused = ws
        .patch("*** Update File: menu.txt\n@@\n-menu\n+メニュー")
        .await
        .expect_err("the patch is refused");
    assert_eq!(
        refused,
        "menu.txt was not changed: the text contains 'メ', which windows-1252 cannot represent. The file keeps its encoding when it is written, so use only characters that encoding has."
    );
    assert_eq!(ws.get("menu.txt").await, Some(original));
    let edit = ws
        .edit(json!({"path": "menu.txt", "old_string": "menu", "new_string": "メニュー"}))
        .await
        .expect_err("the edit is refused");
    assert_eq!(refused, edit);
}
