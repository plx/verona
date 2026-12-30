//! Exercise every symbol operation through the normal registry and stdio (#213).

#![cfg(test)]

mod spelling;

use serde_json::{Value, json};
use spelling::{NAME as SPECIAL, SPELLINGS};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, ThreadId},
    time::Duration,
};
use verona_lsp::{
    client::{ClientError, CloseReason},
    manager::ManagerError,
    registry::Registry,
    source::SourceError,
    symbols::{AuthorizedFile, SymbolTool},
};
use verona_permissions::paths::{Access, PathPolicy};
use verona_tools::{
    context::{EnvironmentHandle, ReadPathFilter, ToolContext, test_operation_id},
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
};
use verona_tools_fs::visibility::PathVisibility;

/// Allows every file but `denied.sym`, and is never asked on the thread that
/// made it, which runs the async runtime.
#[derive(Debug)]
struct Filter(ThreadId);
impl ReadPathFilter for Filter {
    fn allows(&self, path: &Path) -> bool {
        assert_ne!(thread::current().id(), self.0, "on a runtime worker");
        !path.ends_with("denied.sym")
    }
}

const SOURCE: &str = "🚩 def greet():\ngreet()\n";
/// A symbol tool over a temporary workspace, which is removed on drop.
struct Fixture {
    root: PathBuf,
    /// The queried file, below the root.
    source: PathBuf,
    tools: ToolRegistry,
    ctx: ToolContext,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        Self::seeing(mode, PathVisibility::default())
    }

    fn seeing(mode: &str, visibility: PathVisibility) -> Self {
        Self::for_file("names #1.sym", &[mode], visibility)
    }

    /// The server's other files are next to `source`.
    fn for_file(source: impl Into<PathBuf>, args: &[&str], visibility: PathVisibility) -> Self {
        let relative = source.into();
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path().canonicalize().expect("canonical directory");
        let source = root.join(&relative);
        let folder = source.parent().expect("a folder");
        fs::create_dir_all(folder).expect("folder");
        fs::write(&source, SOURCE).expect("source");
        fs::write(folder.join("other.sym"), "\n\ngreet()\n").expect("other");
        fs::write(folder.join("prepared.sym"), "def body():\ngreet()\n").expect("prepared caller");
        fs::write(folder.join("denied.sym"), "hidden").expect("denied");
        let script = verona_testkit::package_path!("tests/symbols.py");
        let args = [&[script.as_str()], args].concat();
        let defs = serde_json::from_value(json!({"fixture":{
            "command":verona_testkit::checkout::python(),"args":args,
            "languages":{"example":["sym"]}
        }}))
        .expect("fixture");
        // The test process's `PATH`, which the host would pass in.
        #[expect(
            clippy::disallowed_methods,
            reason = "the test passes its own PATH to the registry, as the host passes its snapshot's"
        )]
        let path = std::env::var_os("PATH").unwrap_or_default();
        let search = std::env::split_paths(&path);
        let registry = Registry::new(defs)
            .expect("registry")
            .with_search_path(search);
        let tool = SymbolTool::new(registry, &root)
            .expect("symbol tool")
            .with_visibility(visibility);
        let mut tools = ToolRegistry::new();
        tools
            .register(ToolOrigin::Builtin, Arc::new(tool))
            .expect("register tool");
        let ctx = authorized(&root, &source);
        Self {
            root,
            source: relative,
            tools,
            ctx,
            _dir: dir,
        }
    }
    async fn query(&self, mut args: Value) -> Value {
        args["path"] = json!(self.source);
        let result = self
            .tools
            .try_call("lsp", &self.ctx, args)
            .await
            .expect("query");
        assert!(!result.is_error);
        assert!(
            result
                .joined_text()
                .contains("Untrusted language-server evidence")
        );
        let value = result.structured.expect("structured result");
        for hidden in [
            "denied.sym",
            "hidden",
            "outside.sym",
            "keep-opaque",
            "never.execute",
        ] {
            assert!(!value.to_string().contains(hidden), "{value}");
        }
        value
    }

    /// Run a query that fails. The model must see only `text`.
    async fn failed_query(&self, mut args: Value, text: &str) -> ToolError {
        args["path"] = json!(self.source);
        let error = self
            .tools
            .try_call("lsp", &self.ctx, args)
            .await
            .expect_err("the query fails");
        assert_eq!(error.clone().into_result(), ToolResult::error(text));
        error
    }

    /// Wait for the server to create a file in its working directory.
    async fn signal(&self, name: &str) {
        let path = self.root.join(name);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture signal");
    }
}

/// The context of a call that may read `file`.
fn authorized(root: &Path, file: &Path) -> ToolContext {
    let checked = PathPolicy::new(root)
        .expect("path policy")
        .check(file, Access::Read)
        .expect("authorized source");
    ToolContext::new(test_operation_id(1))
        .with_environment(EnvironmentHandle::new(AuthorizedFile::new(checked)))
        .with_read_filter(Arc::new(Filter(thread::current().id())))
}

/// The client's error, which the tool error keeps as its source.
fn client_error(error: &ToolError) -> &ClientError {
    match error.source().and_then(|source| source.downcast_ref()) {
        Some(ManagerError::Client(source)) => source,
        _ => panic!("expected the client's error, got {error:?}"),
    }
}

/// The text the model sees when the server fails, whatever the reason.
const UNAVAILABLE: &str = "The language server was unavailable or did not support this request.";

/// A method the server can fail and a query that then fails with it: while
/// the server starts, in the outline, and in the operation's own request.
fn failing_queries() -> [(&'static str, Value); 3] {
    [
        ("initialize", json!({"operation":"document_symbols"})),
        (
            "textDocument/documentSymbol",
            json!({"operation":"document_symbols"}),
        ),
        (
            "textDocument/hover",
            json!({"operation":"hover","symbol":"greet"}),
        ),
    ]
}

#[tokio::test]
async fn symbol_name_selects_the_declaration_and_filters_secondary_locations() {
    let f = Fixture::new("--record");
    let references = f
        .query(json!({"operation":"references","symbol":"greet"}))
        .await;
    let rows = references["items"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["range"]["start"], json!({"line":1,"column":8}));
    assert_eq!(rows[1]["range"]["start"], json!({"line":2,"column":1}));
    assert_eq!(rows[2]["path"], "other.sym");
    let definition = f
        .query(json!({"operation":"definition","symbol":"greet"}))
        .await;
    assert_eq!(definition["items"][0], rows[0]);
    let hover = f.query(json!({"operation":"hover","symbol":"greet"})).await;
    assert_eq!(hover["contents"]["value"], "A greeting.");
    let chosen = f
        .query(json!({"operation":"hover","symbol":"greet","occurrence":2}))
        .await;
    assert_eq!(chosen["contents"], "second occurrence");
    let outline = f.query(json!({"operation":"document_symbols"})).await;
    assert_eq!(outline["items"][1]["name"], "greet");
    let workspace = f
        .query(json!({"operation":"workspace_symbols","symbol":"greet"}))
        .await;
    assert_eq!(workspace["items"].as_array().unwrap().len(), 1);
}

/// The read filter allows each of these files. The ignore file hides it (#869).
#[tokio::test]
async fn locations_in_a_file_the_model_may_not_see_are_left_out() {
    let references = json!({"operation":"references","symbol":"greet"});
    let f = Fixture::new("--record");
    fs::write(f.root.join(".veronaignore"), "other.sym\n").unwrap();
    let seen = f.query(references.clone()).await;
    assert_eq!(seen["items"].as_array().unwrap().len(), 2);
    assert!(!seen.to_string().contains("other.sym"), "{seen}");
    // The result says nothing of what it left out, since a count would tell
    // whether a hidden file mentions the symbol.
    assert_eq!(seen["truncated"], false);
    assert_eq!(seen.as_object().unwrap().len(), 2);
    // Nor of a location that it cannot resolve, which may be hidden (#1361).
    fs::remove_file(f.root.join(".veronaignore")).unwrap();
    fs::remove_file(f.root.join("other.sym")).unwrap();
    assert_eq!(f.query(references.clone()).await, seen);
    fs::write(f.root.join("other.sym"), "\n\ngreet()\n").unwrap();
    fs::write(f.root.join(".veronaignore"), "other.sym\n").unwrap();
    // A rename that would change a hidden file is not previewed at all.
    let rename = json!({
        "operation":"rename","symbol":"greet","new_name":"welcome","path":"names #1.sym"
    });
    let blocked = f.tools.try_call("lsp", &f.ctx, rename).await;
    assert!(blocked.is_err(), "{blocked:?}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // The same file, reached through a hidden directory on the way.
        let f = Fixture::new("--record");
        fs::rename(f.root.join("other.sym"), f.root.join("real.sym")).unwrap();
        fs::create_dir(f.root.join("secrets")).unwrap();
        symlink("../real.sym", f.root.join("secrets/out")).unwrap();
        symlink("secrets/out", f.root.join("other.sym")).unwrap();
        let seen = f.query(references.clone()).await;
        assert!(seen.to_string().contains("real.sym"), "{seen}");
        fs::write(f.root.join(".veronaignore"), "secrets/\n").unwrap();
        let seen = f.query(references).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 2);
        assert!(!seen.to_string().contains("real.sym"), "{seen}");
    }
}

/// A server can encode more or fewer characters than Verona does, among
/// them some that a URI may not hold (#1433, #1448).
#[tokio::test]
async fn a_path_with_special_characters_gets_the_same_answers_in_every_spelling() {
    let source = format!("{SPECIAL}/{SPECIAL}.sym");
    let build = |mode: &[&str], spelling: &[&str]| {
        Fixture::for_file(
            &source,
            &[mode, spelling].concat(),
            PathVisibility::default(),
        )
    };
    let mut expected = None;
    for spelling in SPELLINGS {
        let f = build(&[], spelling);
        let mut answers = Vec::new();
        for query in [
            json!({"operation":"references","symbol":"greet"}),
            json!({"operation":"definition","symbol":"greet"}),
            json!({"operation":"workspace_symbols","symbol":"greet"}),
            json!({"operation":"incoming_calls","symbol":"greet"}),
            json!({"operation":"outgoing_calls","symbol":"greet"}),
            json!({"operation":"rename","symbol":"greet","new_name":"welcome"}),
            json!({"operation":"code_actions","symbol":"greet"}),
            json!({"operation":"formatting"}),
        ] {
            answers.push(f.query(query).await);
        }
        let references = answers[0]["items"].as_array().unwrap();
        let paths: Vec<_> = references.iter().map(|row| &row["path"]).collect();
        assert_eq!(
            paths,
            [&source, &source, &format!("{SPECIAL}/other.sym")],
            "{spelling:?}"
        );
        assert_eq!(answers[5]["edits"].as_array().unwrap().len(), 2);
        assert_eq!(
            &answers,
            expected.get_or_insert_with(|| answers.clone()),
            "{spelling:?}"
        );

        // A flat outline names the document of each symbol.
        let outline = json!({"operation":"document_symbols"});
        let outline = build(&["--flat"], spelling).query(outline).await;
        let names: Vec<_> = outline["items"].as_array().unwrap().iter().collect();
        assert_eq!(names.len(), 1, "{spelling:?}: {outline}");
        assert_eq!(names[0]["name"], "greet");
        // The server checks that it gets back its diagnostics for the document.
        let actions = json!({"operation":"code_actions","symbol":"greet"});
        build(&["--diagnostics"], spelling).query(actions).await;
    }
}

#[tokio::test]
async fn a_hidden_file_stays_hidden_in_every_spelling() {
    let source = format!("{SPECIAL}/{SPECIAL}.sym");
    let more: [&[&str]; 4] = [
        &["--spell=other:%6Fther"],
        &["--spell=%20: ", "--spell=other:%6Fther"],
        &["--spell=/other:/folder/%2E%2E/other"],
        &["--spell=/other:/%2E%2Fother"],
    ];
    for spelling in SPELLINGS.into_iter().chain(more) {
        let f = Fixture::for_file(&source, spelling, PathVisibility::default());
        let references = json!({"operation":"references","symbol":"greet"});
        let seen = f.query(references.clone()).await;
        assert!(seen.to_string().contains("other.sym"), "{spelling:?}");

        // Brackets and braces mean something else in a pattern.
        let folder = SPECIAL.replace(['[', ']', '{', '}'], "?");
        let ignored = format!("{folder}/other.sym\n");
        fs::write(f.root.join(".veronaignore"), ignored).unwrap();
        let seen = f.query(references).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 2, "{spelling:?}");
        assert!(!seen.to_string().contains("other"), "{spelling:?}: {seen}");
        let withheld = f
            .failed_query(
                json!({"operation":"rename","symbol":"greet","new_name":"welcome"}),
                "Permission denied: The proposed change includes an inaccessible document.",
            )
            .await;
        assert!(
            matches!(withheld, ToolError::PermissionDenied { .. }),
            "{spelling:?}"
        );
    }
}

#[tokio::test]
async fn a_file_the_model_may_not_see_is_refused_before_a_server_starts() {
    let f = Fixture::new("--record");
    fs::write(f.root.join(".veronaignore"), "names*\n").unwrap();
    let query = json!({"operation":"document_symbols","path":"names #1.sym"});
    let source = f.root.join("names #1.sym");
    for exists in [true, false] {
        // The answer does not say whether the file exists.
        if !exists {
            fs::remove_file(&source).unwrap();
        }
        let error = f.tools.try_call("lsp", &f.ctx, query.clone()).await;
        assert_eq!(
            error.unwrap_err().to_string(),
            "Permission denied: `names #1.sym` is excluded by a .veronaignore file, so the agent \
             may not read it. That file asks to keep the agent away from the path, and no \
             permission rule or approval overrides it. Ask the user to change .veronaignore if \
             you need this path."
        );
    }
    fs::write(&source, SOURCE).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // An allowed name that leads through a hidden directory to an allowed
        // file.
        fs::write(f.root.join(".veronaignore"), "secrets/\n").unwrap();
        fs::create_dir(f.root.join("secrets")).unwrap();
        symlink("../names #1.sym", f.root.join("secrets/out")).unwrap();
        symlink("secrets/out", f.root.join("chain.sym")).unwrap();
        let checked = PathPolicy::new(&f.root)
            .unwrap()
            .check(Path::new("chain.sym"), Access::Read)
            .unwrap();
        let ctx = f
            .ctx
            .clone()
            .with_environment(EnvironmentHandle::new(AuthorizedFile::new(checked)));
        let chain = json!({"operation":"document_symbols","path":"chain.sym"});
        let error = f.tools.try_call("lsp", &ctx, chain).await.unwrap_err();
        assert!(
            error.to_string().starts_with(
                "Permission denied: `chain.sym` follows symbolic links through a path a \
                 .veronaignore file excludes, so the agent may not read it."
            ),
            "{error}"
        );
    }
    assert!(!f.root.join("server-started").exists());

    fs::remove_file(f.root.join(".veronaignore")).unwrap();
    assert!(f.tools.try_call("lsp", &f.ctx, query).await.is_ok());
    assert!(f.root.join("server-started").exists());
}

/// Nobody knows what an ignore file hides that cannot be read, so the tool
/// takes every file it could hide for a hidden one (#1295).
#[tokio::test]
async fn an_unreadable_ignore_file_hides_what_it_might_exclude() {
    #[cfg(unix)]
    {
        let f = Fixture::new("--record");
        fs::create_dir(f.root.join("sub")).unwrap();
        fs::rename(f.root.join("other.sym"), f.root.join("sub/real.sym")).unwrap();
        let references = json!({"operation":"references","symbol":"greet"});
        std::os::unix::fs::symlink("sub/real.sym", f.root.join("other.sym")).unwrap();
        let seen = f.query(references.clone()).await;
        assert!(seen.to_string().contains("real.sym"), "{seen}");
        fs::create_dir(f.root.join("sub/.veronaignore")).unwrap();
        let seen = f.query(references).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 2);
        assert!(!seen.to_string().contains("sub"), "{seen}");
    }

    let f = Fixture::new("--record");
    fs::create_dir(f.root.join(".veronaignore")).unwrap();
    let query = json!({"operation":"document_symbols","path":"names #1.sym"});
    let error = f.tools.try_call("lsp", &f.ctx, query).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Permission denied: `names #1.sym` cannot be checked, because the ignore file \
         `.veronaignore` cannot be read: it is a directory. That file may ask to keep the agent \
         away from the path, so the agent may not read it, and no permission rule or approval \
         overrides that. Ask the user to fix or remove `.veronaignore`."
    );
    assert!(!f.root.join("server-started").exists());
}

#[test]
fn the_description_names_the_filter_it_was_given() {
    use verona_tools::tool::Tool;
    use verona_tools_fs::visibility::PathVisibility;

    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::new(std::collections::BTreeMap::new()).unwrap();
    let tool = SymbolTool::new(registry, dir.path()).unwrap();
    let base = "Rename, code actions and formatting return edit previews only.";
    assert!(
        tool.description().contains(&format!(
            "{base} Paths that a .veronaignore file excludes cannot be queried,"
        )),
        "{}",
        tool.description()
    );
    let open = tool.with_visibility(PathVisibility::everything());
    assert!(open.description().ends_with(base), "{}", open.description());
}

#[tokio::test]
async fn call_sites_belong_to_the_caller_even_if_preparation_selected_a_different_file() {
    let f = Fixture::new("--redirect-caller");
    for (operation, edge, caller, line) in [
        ("outgoing_calls", "to", "prepared.sym", 2),
        ("incoming_calls", "from", "other.sym", 3),
    ] {
        let hierarchy = f
            .query(json!({"operation":operation,"symbol":"greet"}))
            .await;
        let entry = &hierarchy["items"][0];
        assert_eq!(hierarchy["items"].as_array().unwrap().len(), 1);
        assert_eq!(entry["name"], edge);
        assert_eq!(entry["path"], "other.sym");
        assert_eq!(entry["caller_path"], caller);
        assert_eq!(entry["call_sites_truncated"], false);
        assert_eq!(
            entry["call_sites"][0]["start"],
            json!({"line":line,"column":1})
        );
    }
    let many = Fixture::new("--many-sites");
    let calls = many
        .query(json!({"operation":"outgoing_calls","symbol":"greet"}))
        .await;
    assert_eq!(calls["items"][0]["call_sites_truncated"], true);
    assert_eq!(
        calls["items"][0]["call_sites"].as_array().unwrap().len(),
        200
    );
    let denied = Fixture::new("--deny-caller");
    let args = json!({"operation":"outgoing_calls","symbol":"greet","path":"names #1.sym"});
    assert!(
        denied
            .tools
            .try_call("lsp", &denied.ctx, args)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn code_actions_include_only_diagnostics_on_the_symbol() {
    let f = Fixture::new("--diagnostics");
    let actions = f
        .query(json!({"operation":"code_actions","symbol":"greet"}))
        .await;
    assert_eq!(actions["items"][0]["title"], "Rename");
}

#[tokio::test]
async fn a_text_match_at_eof_uses_the_same_utf16_end_as_an_incremental_edit() {
    let f = Fixture::new("--eof");
    fs::write(
        f.root.join("names #1.sym"),
        "🚩 def greet\r\nbody\rheading\n🍵 target",
    )
    .unwrap();
    let actions = f
        .query(json!({"operation":"code_actions","symbol":"target"}))
        .await;
    assert_eq!(
        actions["items"][0]["edits"][0]["range"],
        json!({"start":{"line":4,"column":4},"end":{"line":4,"column":10}})
    );
}

#[tokio::test]
async fn edits_are_complete_previews_and_never_change_files_or_invoke_commands() {
    let f = Fixture::new("--record");
    let rename = f
        .query(json!({"operation":"rename","symbol":"greet","new_name":"welcome"}))
        .await;
    assert_eq!(rename["edits"].as_array().unwrap().len(), 2);
    let blocked = f
        .tools
        .try_call(
            "lsp",
            &f.ctx,
            json!({
                "operation":"rename","symbol":"greet","new_name":"forbidden","path":"names #1.sym"
            }),
        )
        .await;
    assert!(blocked.is_err());
    let actions = f
        .query(json!({"operation":"code_actions","symbol":"greet"}))
        .await;
    assert_eq!(actions["items"][0]["edits"][0]["new_text"], "welcome");
    assert_eq!(actions["items"][1]["requires_command"], true);
    let format = f.query(json!({"operation":"formatting"})).await;
    assert_eq!(format["edits"][0]["new_text"], "    greet");
    assert_eq!(
        fs::read_to_string(f.root.join("names #1.sym")).unwrap(),
        SOURCE
    );
    assert_eq!(
        fs::read_to_string(f.root.join("other.sym")).unwrap(),
        "\n\ngreet()\n"
    );
}

#[tokio::test]
async fn invalid_inputs_and_changed_targets_are_rejected_before_startup() {
    let f = Fixture::new("--record");
    for args in [
        json!({"operation":"references","symbol":"greet","path":"other.sym"}),
        json!({"operation":"references","path":"names #1.sym","line":0,"column":0}),
        json!({"operation":"references","path":"names #1.sym","symbol":"greet","occurrence":0}),
        json!({"operation":"rename","path":"names #1.sym","symbol":"greet"}),
        json!({"operation":"workspace_symbols","path":"names #1.sym","symbol":" "}),
    ] {
        assert!(f.tools.try_call("lsp", &f.ctx, args).await.is_err());
    }
    assert!(!f.root.join("server-started").exists());
}

#[tokio::test]
async fn arguments_that_do_not_decode_are_refused_with_the_reason() {
    let f = Fixture::new("--record");
    for (args, reason) in [
        (
            json!({"operation":"hover","path":"names #1.sym","line":3}),
            "unknown field `line`",
        ),
        (
            json!({"operation":"rename_all","path":"names #1.sym"}),
            "unknown variant `rename_all`",
        ),
        (json!({"operation":"hover"}), "missing field `path`"),
    ] {
        let error = f.tools.try_call("lsp", &f.ctx, args).await.unwrap_err();
        assert!(
            matches!(&error, ToolError::InvalidArguments { message, .. } if message.contains(reason)),
            "{error:?}"
        );
    }
}

/// The path of the call is resolved again once the approved file is read.
#[tokio::test]
async fn a_path_that_no_longer_leads_to_the_approved_file_is_told_from_a_failed_lookup() {
    let f = Fixture::new("--record");
    let ask = async |path: &str| {
        let args = json!({"operation":"document_symbols","path":path});
        f.tools.try_call("lsp", &f.ctx, args).await.unwrap_err()
    };
    for changed in ["other.sym", "gone.sym"] {
        let error = ask(changed).await;
        assert!(
            matches!(&error, ToolError::PermissionDenied { .. }),
            "{error:?}"
        );
    }
    #[cfg(unix)]
    {
        let error = ask("other.sym/below").await;
        assert_eq!(
            error.clone().into_result(),
            ToolResult::error("The source file could not be read.")
        );
        let source = error.source().and_then(|source| source.downcast_ref());
        assert!(
            matches!(
                source,
                Some(SourceError::Metadata(cause))
                    if cause.kind() == std::io::ErrorKind::NotADirectory
            ),
            "{error:?}"
        );
    }
    assert!(!f.root.join("server-started").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_that_cannot_be_resolved_is_not_reported_as_a_file_without_a_server() {
    use std::{io::ErrorKind, os::unix::fs::PermissionsExt};
    use verona_permissions::paths::PathViolation;

    // With ignore files on, a directory that cannot be searched is refused
    // before this, since an ignore file in it might hide the file.
    let f = Fixture::seeing("--record", PathVisibility::everything());
    let folder = f.root.join("folder");
    let file = folder.join("source.sym");
    fs::create_dir(&folder).unwrap();
    fs::write(&file, SOURCE).unwrap();
    let ctx = authorized(&f.root, &file);
    let expect = async |kind| {
        let args = json!({"operation":"document_symbols","path":"folder/source.sym"});
        let error = f.tools.try_call("lsp", &ctx, args).await.unwrap_err();
        assert_eq!(error.clone().into_result(), ToolResult::error(UNAVAILABLE));
        let source = error.source().and_then(|source| source.downcast_ref());
        assert!(
            matches!(
                source,
                Some(ManagerError::Path(PathViolation::Unresolvable { source, .. }))
                    if source.kind() == kind
            ),
            "{error:?}"
        );
    };
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
    // Root can search any directory.
    if fs::metadata(&file).is_err() {
        expect(ErrorKind::PermissionDenied).await;
    }
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    fs::write(&folder, "a regular file").unwrap();
    expect(ErrorKind::NotADirectory).await;
    assert!(!f.root.join("server-started").exists());
}

#[tokio::test]
async fn the_symbol_tool_refuses_missing_and_unsupported_sources_and_accepts_an_exact_fit() {
    const UNSUPPORTED: &str = "Expected a UTF-8 source file of at most 2 MiB.";
    let f = Fixture::new("--record");
    let file = f.root.join("names #1.sym");
    let limit = 2 * 1024 * 1024;
    let refused = async |text| {
        let error = f
            .failed_query(json!({"operation":"document_symbols"}), text)
            .await;
        assert!(error.source().is_none(), "{error:?}");
    };
    for contents in [vec![0; limit + 1], vec![0xff]] {
        fs::write(&file, contents).unwrap();
        refused(UNSUPPORTED).await;
    }
    fs::remove_file(&file).unwrap();
    refused("The source file does not exist. Check the path.").await;
    fs::create_dir(&file).unwrap();
    refused(UNSUPPORTED).await;
    fs::remove_dir(&file).unwrap();
    assert!(!f.root.join("server-started").exists());
    fs::write(file, SOURCE.to_owned() + &" ".repeat(limit - SOURCE.len())).unwrap();
    let outline = f.query(json!({"operation":"document_symbols"})).await;
    assert_eq!(outline["items"][1]["name"], "greet");
}

#[cfg(unix)]
#[tokio::test]
async fn a_source_file_that_cannot_be_opened_keeps_the_cause_and_starts_no_server() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("--record");
    let file = f.root.join("names #1.sym");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&file).is_ok() {
        // Root can open any file. A unit test in `src/symbols.rs` checks the
        // result of a failed open for every user.
        return;
    }
    let error = f
        .failed_query(
            json!({"operation":"document_symbols"}),
            "The source file could not be read.",
        )
        .await;
    let source = error.source().and_then(|source| source.downcast_ref());
    assert!(
        matches!(
            source,
            Some(SourceError::Open(cause)) if cause.kind() == std::io::ErrorKind::PermissionDenied
        ),
        "{error:?}"
    );
    assert!(!f.root.join("server-started").exists());
}

#[tokio::test]
async fn cancelling_a_pending_symbol_request_notifies_the_server_and_releases_the_buffer() {
    let f = Fixture::new("--hold");
    let request = f.tools.try_call(
        "lsp",
        &f.ctx,
        json!({"path":"names #1.sym","operation":"hover","symbol":"greet"}),
    );
    let (result, ()) = tokio::join!(request, async {
        f.signal("request-seen").await;
        f.ctx.cancellation().cancel();
    });
    assert!(matches!(result, Err(ToolError::Cancelled)));
    f.signal("request-cancelled").await;
    let next = ToolContext::new(test_operation_id(1))
        .with_environment(f.ctx.environment().unwrap().clone())
        .with_read_filter(Arc::new(Filter(thread::current().id())));
    f.tools
        .try_call(
            "lsp",
            &next,
            json!({"operation":"document_symbols","path":"names #1.sym"}),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_query_error_keeps_the_disconnect_of_a_server_that_exits() {
    for (method, args) in failing_queries() {
        let f = Fixture::new(&format!("--exit={method}"));
        let error = f.failed_query(args, UNAVAILABLE).await;
        let ClientError::Closed(Some(reason)) = client_error(&error) else {
            panic!("{method}: {error:?}");
        };
        assert!(
            matches!(**reason, CloseReason::OutputClosed),
            "{method}: {reason:?}"
        );
    }
}

#[tokio::test]
async fn a_query_error_keeps_the_error_that_the_server_returned() {
    for (method, args) in failing_queries() {
        let f = Fixture::new(&format!("--reject={method}"));
        let error = f.failed_query(args, UNAVAILABLE).await;
        let ClientError::Response(response) = client_error(&error) else {
            panic!("{method}: {error:?}");
        };
        assert_eq!(response.message, "private server text", "{method}");
    }
}

#[tokio::test]
async fn a_query_that_reaches_its_deadline_keeps_the_servers_timeout() {
    let f = Fixture::new("--hold");
    let (error, ()) = tokio::join!(
        f.failed_query(
            json!({"operation":"hover","symbol":"greet"}),
            "The tool call timed out after 30s.",
        ),
        async {
            f.signal("request-seen").await;
            // The server stays silent from here, so skip to the deadline.
            tokio::time::pause();
        }
    );
    assert!(matches!(error, ToolError::Timeout { .. }), "{error:?}");
    assert!(
        matches!(client_error(&error), ClientError::Timeout(_)),
        "{error:?}"
    );
}
