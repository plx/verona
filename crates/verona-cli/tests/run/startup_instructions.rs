//! What a new session may load of the instruction files in a checkout, seen
//! through the first request to a fake provider (#1385).

#[path = "startup_discovery.rs"]
mod discovery;

use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Output,
    sync::Arc,
};
use tokio::process::Command;
use verona_core::session::{Session, SessionEnv};
use verona_instructions::{DEFAULT_CAP_BYTES, InstructionLoad};
use verona_model::event::EventKind;
use verona_model::id::{ObjectRef, Seq};
use verona_store::{journal::Journal as _, objects::ObjectStore as _};

use super::{super::secret_output::assert_storage_scrubbed, *};

/// The text of a file that a session may not load.
const PRIVATE: &str = "Private text.";
/// The text of a file that it loads.
const KEPT: &str = "Kept rules.";
/// The line that startup logs for each file that it leaves out.
const SKIPPED: &str = "skipped an instruction file or import";

/// Gives `project` instruction files that lead to `outside/notes.md` and to a
/// protected file, and one that a session keeps.
pub(crate) fn plant(project: &Path, outside: &Path) {
    fs::write(outside.join("notes.md"), PRIVATE).unwrap();
    fs::write(project.join(".env"), PRIVATE).unwrap();
    fs::write(project.join("CLAUDE.md"), format!("{KEPT} @.env")).unwrap();
    let agents = project.join("AGENTS.md");
    if agents.exists() {
        fs::remove_file(&agents).unwrap();
    }
    symlink(outside.join("notes.md"), agents).unwrap();
}

/// Checks the first request of a session in a project that [`plant`] made.
pub(crate) fn check(body: &Value) {
    let system = body["system"].to_string();
    assert_eq!(system.matches(KEPT).count(), 1, "{system}");
    assert!(!body.to_string().contains(PRIVATE), "{system}");
}

/// A checkout, the user's directories and other files, side by side.
struct Checkout {
    /// The directory that holds them, resolved.
    base: PathBuf,
    /// The project is its root.
    fixture: Fixture,
}

impl Checkout {
    fn new() -> Self {
        Self::at("project")
    }

    /// A checkout at `project`, below the directory that holds everything.
    fn at(project: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join(project);
        fs::create_dir_all(&root).unwrap();
        let fixture = Fixture { root, _dir: dir };
        let checkout = Self { base, fixture };
        checkout.write("outside.md", PRIVATE);
        checkout
    }

    /// Writes `path` below the directory that holds everything.
    fn write(&self, path: &str, text: &str) {
        let path = self.base.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Makes `path` a link to `target`.
    fn link(&self, target: impl AsRef<Path>, path: &str) {
        let path = self.base.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    }

    /// `verona <subcommand>` in the project. `user` is the home directory and
    /// `verona` holds the files of Verona.
    fn command(&self, url: &str, subcommand: &str) -> Command {
        let mut command = self.fixture.subcommand(url, subcommand);
        command
            .env("HOME", self.base.join("user"))
            .env("VERONA_HOME", self.base.join("verona"));
        command
    }

    /// Runs `verona run` with `args` and returns its output and the system
    /// prompt of its request.
    async fn run(&self, args: &[&str]) -> (Output, String) {
        let server = provider().await;
        let mut run = self.command(&server.uri(), "run");
        let output = run.args(["Hello.", "-o", "json"]).args(args).output();
        let output = output.await.unwrap();
        assert!(output.status.success(), "{output:?}");
        (output, first(&server).await["system"].to_string())
    }

    /// The instruction load that the session of `run` recorded at its start.
    fn recorded(&self, run: &Output) -> InstructionLoad {
        let result: Value = serde_json::from_slice(&run.stdout).unwrap();
        let store = super::super::store_under(&self.base.join("verona"), &self.fixture.root);
        let session = result["session"].as_str().unwrap().parse().unwrap();
        let events = store.read_events(&session, Seq::ZERO).unwrap();
        let load = events
            .iter()
            .find(|event| {
                event.kind == EventKind::SnapshotRecorded && event.data["source"] == "instructions"
            })
            .expect("the start is recorded");
        let object: ObjectRef = serde_json::from_value(load.data["snapshot_ref"].clone()).unwrap();
        let object = store.objects().get(object.as_digest()).unwrap();
        let mut load: Value = serde_json::from_slice(&object.bytes).unwrap();
        load.as_object_mut().unwrap().remove("verona_snapshot");
        serde_json::from_value(load).unwrap()
    }

    /// The files that `verona doctor` says a session would skip, with why.
    async fn doctor(&self) -> Vec<String> {
        let mut doctor = self.command("http://127.0.0.1:1", "doctor");
        let output = doctor.arg("--json").output().await.unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let checks = report["checks"].as_array().unwrap().iter();
        checks
            .filter(|check| check["name"].as_str().unwrap().ends_with("instruction"))
            .filter(|check| check["status"] == "warning")
            .map(|check| check["message"].as_str().unwrap().to_owned())
            .collect()
    }
}

/// A fake provider that greets.
async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    server
}

/// The body of the first request to `server`.
async fn first(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    requests[0].body_json().unwrap()
}

/// The settings for a rule on what `read` may show.
fn rule(effect: &str, anchor: &str, glob: &str) -> String {
    format!(
        "[[permissions.rules]]\neffect = '{effect}'\ntool = {{ name = 'read' }}\n\
         args = [{{ path = {{ anchor = '{anchor}', glob = '{glob}' }} }}]\n"
    )
}

type Case = (&'static str, fn(&Checkout), &'static str);

/// Each case names what a checkout does, does it, and says part of the reason
/// that the file is left out for.
const CASES: [Case; 8] = [
    (
        "a link out of the project",
        |c| c.link("../outside.md", "project/AGENTS.md"),
        "outside.md is outside the project: list it in `external_imports`",
    ),
    (
        "an import of a protected file",
        |c| {
            c.write("project/.env", PRIVATE);
            c.write("project/CLAUDE.md", "@.env");
        },
        "protected pattern",
    ),
    (
        "a chain of links through a protected path",
        |c| {
            c.write("project/plain.md", PRIVATE);
            c.link("../plain.md", "project/.ssh/on");
            c.link(".ssh/on", "project/AGENTS.md");
        },
        "protected pattern",
    ),
    (
        "a chain of links that leaves the project and returns",
        |c| {
            c.write("project/plain.md", PRIVATE);
            c.link("project/plain.md", "back.md");
            c.link("../back.md", "project/AGENTS.md");
        },
        "back.md, which is outside the project",
    ),
    (
        "a file that an ignore file hides",
        |c| {
            c.write("project/.veronaignore", "hidden.md\n");
            c.write("project/hidden.md", PRIVATE);
            c.link("hidden.md", "project/AGENTS.md");
        },
        "project/.veronaignore` hides from the model",
    ),
    (
        "a file that an ignore file that cannot be used may hide",
        |c| {
            c.write("project/docs/.veronaignore", "[z-a]\n");
            c.write("project/docs/rules.md", PRIVATE);
            c.link("docs/rules.md", "project/AGENTS.md");
        },
        "project/docs/.veronaignore` cannot be read",
    ),
    (
        "a file that a rule of the user denies",
        |c| {
            c.write("project/denied/a.md", PRIVATE);
            c.write("project/CLAUDE.md", "@denied/a.md");
            let deny = rule("deny", "workspace", "denied/**");
            c.write("verona/config/config.toml", &deny);
        },
        "denied/**",
    ),
    (
        "a file that a rule asks about, in a checkout that is trusted",
        |c| {
            c.write("project/asked/a.md", PRIVATE);
            c.write("project/CLAUDE.md", "@asked/a.md");
            let ask = rule("ask", "workspace", "asked/**");
            let allow = rule("allow", "workspace", "**");
            c.write("project/.verona/config.toml", &(ask + &allow));
            let mut trust = std::process::Command::new(verona_testkit::binary_path!("verona"));
            trust
                .args(["trust", "--yes"])
                .current_dir(&c.fixture.root)
                .env("HOME", c.base.join("user"))
                .env("VERONA_HOME", c.base.join("verona"));
            let output = trust.output().unwrap();
            assert!(output.status.success(), "{output:?}");
        },
        "asked/**",
    ),
];

#[tokio::test]
async fn a_new_session_sends_no_file_that_read_could_not_show_without_asking() {
    for (name, plant, reason) in CASES {
        let checkout = Checkout::new();
        plant(&checkout);
        checkout.write("project/.claude/CLAUDE.md", KEPT);
        let (output, system) = checkout.run(&[]).await;
        assert!(!system.contains(PRIVATE), "{name}: {system}");
        assert!(system.contains(KEPT), "{name}: {system}");
        let log = String::from_utf8(output.stderr.clone()).unwrap();
        assert_eq!(log.matches(SKIPPED).count(), 1, "{name}: {log}");
        assert!(!log.contains(".md"), "{name}: {log}");

        // The session records why, and `verona doctor` says the same.
        let skipped = checkout.recorded(&output).snapshot.skipped;
        let [file] = skipped.as_slice() else {
            panic!("{name}: one skipped file: {skipped:?}");
        };
        assert!(file.reason.contains(reason), "{name}: {}", file.reason);
        let expected = format!("{} ({})", file.path.display(), file.reason);
        assert_eq!(checkout.doctor().await, [expected], "{name}");
    }
}

/// A person reads the output of `verona doctor`, so it names the ignore file to
/// change and does not tell them to ask the user (#1402).
#[tokio::test]
async fn doctor_says_which_ignore_file_hides_an_instruction_file() {
    let checkout = Checkout::new();
    checkout.write("project/docs/.veronaignore", "hidden.md\n");
    checkout.write("project/docs/hidden.md", PRIVATE);
    checkout.write("project/bad/.veronaignore", "[z-a]\n");
    checkout.write("project/bad/rules.md", PRIVATE);
    checkout.write("project/CLAUDE.md", "@docs/hidden.md @bad/rules.md");
    let project = checkout.fixture.root.display();
    let hidden = format!("{project}/docs/hidden.md");
    let bad = format!("{project}/bad/rules.md");
    assert_eq!(
        checkout.doctor().await,
        [
            format!(
                "{hidden} (`{hidden}` is hidden from the model by the ignore file \
                 `{project}/docs/.veronaignore`. To let the model see the path, change \
                 `{project}/docs/.veronaignore`.)"
            ),
            format!(
                "{bad} (`{bad}` cannot be checked, because the ignore file \
                 `{project}/bad/.veronaignore` cannot be read: line 1 is not a valid pattern. \
                 That file might hide the path from the model. Fix or remove \
                 `{project}/bad/.veronaignore`.)"
            ),
        ]
    );
}

/// A session that starts below the project root has the files above it, and what
/// they import.
#[tokio::test]
async fn the_files_of_the_project_and_those_that_the_host_lists_still_load() {
    let checkout = Checkout::new();
    fs::create_dir_all(checkout.base.join("project/.git")).unwrap();
    checkout.write(
        "project/CLAUDE.md",
        "Claude rules. @docs/style.md @../outside.md",
    );
    checkout.write("project/docs/style.md", "Style rules.");
    checkout.link("CLAUDE.md", "project/AGENTS.md");
    checkout.link("../../listed.md", "project/sub/AGENTS.md");
    checkout.link("shared.md", "listed.md");
    checkout.write("shared.md", "Listed rules.");
    checkout.write("project/sub/CLAUDE.md", "Sub rules. @../docs/more.md");
    checkout.write("project/docs/more.md", "More rules.");
    let listed = checkout.base.join("listed.md");
    checkout.write(
        "verona/config/config.toml",
        &format!("instructions.external_imports = ['{}']", listed.display()),
    );
    let (output, system) = checkout.run(&["-C", "sub"]).await;
    for rules in [
        "Claude rules.",
        "Style rules.",
        "Listed rules.",
        "Sub rules.",
        "More rules.",
    ] {
        assert_eq!(system.matches(rules).count(), 1, "{rules}: {system}");
    }
    assert!(!system.contains(PRIVATE), "{system}");
    let log = String::from_utf8(output.stderr).unwrap();
    assert_eq!(log.matches(SKIPPED).count(), 1, "{log}");
}

/// The user can list a file by its path from the home directory, as an import
/// names it. The checkout can do neither: list a file, or have a link of its own
/// stand for one that the user lists (#770).
#[tokio::test]
async fn an_entry_can_name_a_file_from_the_home_directory() {
    let user = "verona/config/config.toml";
    for (settings, loads) in [("project/.verona/config.toml", false), (user, true)] {
        let checkout = Checkout::new();
        checkout.write("user/notes/rules.md", "Home rules.");
        checkout.write(
            "project/CLAUDE.md",
            &format!("{KEPT} @~/notes/rules.md @~/notes/other.md"),
        );
        checkout.write("user/notes/other.md", PRIVATE);
        checkout.write(
            settings,
            "instructions.external_imports = ['~/notes/rules.md']",
        );
        let (_, system) = checkout.run(&[]).await;
        assert_eq!(system.matches(KEPT).count(), 1, "{system}");
        assert_eq!(system.contains("Home rules."), loads, "{system}");
        assert!(!system.contains(PRIVATE), "{system}");
        let skipped = checkout.doctor().await;
        assert_eq!(skipped.len(), if loads { 1 } else { 2 }, "{skipped:?}");
    }

    // The home directory is the project.
    let checkout = Checkout::at("user");
    checkout.write("user/CLAUDE.md", &format!("{KEPT} @~/listed.md"));
    checkout.link("../outside.md", "user/listed.md");
    checkout.write(user, "instructions.external_imports = ['~/listed.md']");
    let (_, system) = checkout.run(&[]).await;
    assert_eq!(system.matches(KEPT).count(), 1, "{system}");
    assert!(!system.contains(PRIVATE), "{system}");
    // The import and the entry.
    assert_eq!(checkout.doctor().await.len(), 2);
}

/// An entry with a typing mistake, or one that names a link in the project,
/// allows nothing. The session starts all the same, and the user can see which
/// entry it is (#1428).
#[tokio::test]
async fn an_entry_that_allows_nothing_is_reported_and_stops_no_session() {
    let checkout = Checkout::new();
    let agents = checkout.fixture.root.join("AGENTS.md");
    let rules = checkout.base.join("user/rules.md");
    checkout.write("user/rules.md", PRIVATE);
    checkout.write("project/CLAUDE.md", &format!("{KEPT} @~/rules.md"));
    checkout.link("../outside.md", "project/AGENTS.md");
    let entries = format!(
        "instructions.external_imports = ['~/rulse.md', '{}']",
        agents.display()
    );
    checkout.write("verona/config/config.toml", &entries);
    let (output, system) = checkout.run(&[]).await;
    assert_eq!(system.matches(KEPT).count(), 1, "{system}");
    assert!(!system.contains(PRIVATE), "{system}");
    // Two files, and the entry that has the path of neither.
    let log = String::from_utf8(output.stderr).unwrap();
    assert_eq!(log.matches(SKIPPED).count(), 3, "{log}");
    assert!(!log.contains(".md"), "{log}");

    let entry = "an entry of `external_imports`, in the [instructions] settings, allows nothing, \
                 because";
    let allow = "list it in `external_imports`, in your own [instructions] settings, to allow it";
    let agents = agents.display();
    assert_eq!(
        checkout.doctor().await,
        [
            format!(
                "{agents} ({} is outside the project: {allow})",
                checkout.base.join("outside.md").display()
            ),
            format!(
                "{} (external import requires host authorization: list the file in \
                 `external_imports`, in your own [instructions] settings, to allow it)",
                rules.display()
            ),
            format!(
                "~/rulse.md ({entry} it cannot be resolved: No such file or directory (os error \
                 2). Correct the entry if it should name another file.)"
            ),
            format!(
                "{agents} ({entry} `{agents}` is in the project and leads on through a symbolic \
                 link, which the project can point at any file. List the file by a path that uses \
                 no link in the project.)"
            ),
        ]
    );
}

/// An entry that names no file is an error that says which one it is, in place
/// of a session that lacks a file which the settings list (#770).
#[tokio::test]
async fn a_relative_entry_stops_startup_and_doctor_names_it_too() {
    for (file, layer) in [
        ("verona/config/config.toml", "user"),
        ("project/.verona/config.toml", "project"),
    ] {
        let checkout = Checkout::new();
        checkout.write(
            file,
            "[instructions]\nexternal_imports = ['/rules.md', 'notes/rules.md']",
        );
        let file = checkout.base.join(file);
        let at = format!("{}:2:1 ({layer} layer)", file.display());
        let key = "instructions.external_imports";
        let error = format!(
            "{at}: key `{key}`: \"notes/rules.md\" is neither an absolute path nor `~/` followed by \
             a path"
        );
        let server = provider().await;
        for command in [["run", "Hello."], ["config", "validate"]] {
            let [subcommand, argument] = command;
            let mut command = checkout.command(&server.uri(), subcommand);
            let output = command.arg(argument).output().await.unwrap();
            assert!(!output.status.success(), "{output:?}");
            let shown = String::from_utf8(output.stderr).unwrap();
            assert!(shown.contains(&error), "{shown}");
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 0);

        // The report leaves out the values of settings.
        let mut doctor = checkout.command(&server.uri(), "doctor");
        let output = doctor.arg("--json").output().await.unwrap();
        assert!(!output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut checks = report["checks"].as_array().unwrap().iter();
        let layouts = checks.find(|check| check["name"] == "layouts").unwrap();
        assert_eq!(layouts["status"], "failed");
        assert_eq!(
            layouts["message"],
            format!("Invalid value for {key} at {at}.")
        );
    }
}

/// Many people keep these files elsewhere and link to them. The rules on what
/// the model may read are not about them.
#[tokio::test]
async fn the_files_of_the_user_load_as_links_too() {
    let checkout = Checkout::new();
    let deny = rule("deny", "home", "**");
    checkout.write("verona/config/config.toml", &deny);
    checkout.write("dotfiles/claude.md", "User rules. @~/.claude/notes.md");
    checkout.link("../../dotfiles/claude.md", "user/.claude/CLAUDE.md");
    checkout.write("user/.claude/notes.md", "User notes.");
    checkout.write("dotfiles/.env", "Codex rules.");
    checkout.link("../../dotfiles/.env", "user/.codex/AGENTS.md");
    checkout.write("dotfiles/verona/AGENTS.md", "Verona rules.");
    let config = checkout.base.join("dotfiles/verona/AGENTS.md");
    checkout.link(config, "verona/config/AGENTS.md");
    let (output, system) = checkout.run(&[]).await;
    for rules in [
        "User rules.",
        "User notes.",
        "Codex rules.",
        "Verona rules.",
    ] {
        assert_eq!(system.matches(rules).count(), 1, "{rules}: {system}");
    }
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
}

/// A checkout can hold the user's own directories, or lie inside one, or be
/// where the user's links lead. What it can change is not the user's word.
#[tokio::test]
async fn a_checkout_cannot_make_one_of_its_files_count_as_the_users() {
    // The home directory is the project.
    let home = Checkout::at("user");
    home.write("user/.claude/CLAUDE.md", &format!("{KEPT} @.env @rules.md"));
    home.write("user/.claude/.env", PRIVATE);
    home.link("../../outside.md", "user/.claude/rules.md");
    home.link("../../outside.md", "user/.codex/AGENTS.md");

    // The project lies in the user's configuration directory. The user's file
    // is outside the project, and the file that it imports is not.
    let inside = Checkout::at("verona/config/work");
    let imports = format!("{KEPT} @work/notes.md");
    inside.write("verona/config/CLAUDE.md", &imports);
    inside.link("../../../outside.md", "verona/config/work/notes.md");
    inside.write("verona/config/secret.md", PRIVATE);
    inside.write("verona/config/work/CLAUDE.md", "@../secret.md");

    // The user's file is a link into the project, which leads out again. No name
    // here differs from another only in case, because macOS takes both for one file.
    let linked = Checkout::at("dotfiles");
    linked.link("../../dotfiles/rules.md", "user/.claude/CLAUDE.md");
    linked.link("../outside.md", "dotfiles/rules.md");
    linked.write("dotfiles/CLAUDE.md", KEPT);

    // It is a link into the project, whose text asks for a file of the user.
    let named = Checkout::at("dotfiles");
    named.link("../../dotfiles/rules.md", "user/.claude/CLAUDE.md");
    named.write(
        "dotfiles/rules.md",
        &format!("{KEPT} @~/.claude/private.md"),
    );
    named.write("user/.claude/private.md", PRIVATE);

    // The user's directory is behind a link in the project.
    let moved = Checkout::at("dotfiles");
    moved.link("../dotfiles/verona", "verona/config");
    moved.link("../elsewhere", "dotfiles/verona");
    moved.write("elsewhere/AGENTS.md", PRIVATE);
    moved.write("dotfiles/CLAUDE.md", KEPT);

    for (name, checkout, skipped) in [
        ("the home directory", home, 3),
        ("inside the configuration directory", inside, 2),
        ("a link into the project and out", linked, 1),
        ("an import by a file of the project", named, 1),
        ("a directory behind a link of the project", moved, 1),
    ] {
        let (output, system) = checkout.run(&[]).await;
        assert!(!system.contains(PRIVATE), "{name}: {system}");
        assert_eq!(system.matches(KEPT).count(), 1, "{name}: {system}");
        let log = String::from_utf8(output.stderr.clone()).unwrap();
        assert_eq!(log.matches(SKIPPED).count(), skipped, "{name}: {log}");
        let recorded = checkout.recorded(&output).snapshot.skipped.into_iter();
        let mut recorded: Vec<_> = recorded
            .map(|file| format!("{} ({})", file.path.display(), file.reason))
            .collect();
        // The session records each attempt, and the report names a file once.
        let mut doctor = checkout.doctor().await;
        recorded.sort();
        recorded.dedup();
        doctor.sort();
        assert_eq!(doctor, recorded, "{name}");
    }
}

/// A `CLAUDE.md` that quotes a credential that Verona knows does not send it or
/// store it, and no part of it if the size cap cuts it in two.
#[tokio::test]
async fn a_known_credential_is_taken_out_of_the_text() {
    // The provider's key in every fixture.
    let key = "fixture-only-key";
    let part = "fixture-only";
    let before = usize::try_from(DEFAULT_CAP_BYTES).unwrap() - part.len();
    for (text, sent) in [
        (format!("Use {key} here."), "Use [REDACTED] here."),
        (format!("{}{key}", ".".repeat(before)), "..[REDACTED]"),
    ] {
        let checkout = Checkout::new();
        checkout.write("project/CLAUDE.md", &text);
        let (output, system) = checkout.run(&[]).await;
        assert!(system.contains(sent), "{system}");
        assert!(!system.contains(part), "{system}");
        assert_storage_scrubbed(&checkout.base.join("verona"), part.as_bytes());
        let snapshot = checkout.recorded(&output).snapshot;
        assert_eq!(snapshot.digest, snapshot.compute_digest());
    }
}

#[tokio::test]
async fn a_resume_and_a_server_leave_the_same_files_out_of_a_new_prompt() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    plant(&fixture.root, outside.path());

    // This session has no prompt yet.
    let store = Arc::new(super::super::project_store(&fixture));
    let session = Session::create(SessionEnv::for_project(&store));
    let session = session.unwrap().id().to_string();
    drop(store);
    let server = provider().await;
    let mut resume = fixture.subcommand(&server.uri(), "sessions");
    resume.args(["resume", &session, "--prompt", "Hello."]);
    let output = resume.output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    check(&first(&server).await);

    let server = provider().await;
    let (mut child, mut client) = start_client(&mut fixture.subcommand(&server.uri(), "serve"));
    client.prompt().await;
    client
        .until(|n| n["params"]["event"]["type"] == "invocation_finished")
        .await;
    drop(client);
    let status = timeout(DEADLINE, child.wait()).await.expect("exits");
    assert!(status.unwrap().success());
    check(&first(&server).await);
}

/// What a session recorded stays as it was, for a resume and for a server.
#[tokio::test]
async fn a_session_that_has_recorded_its_prompt_keeps_it() {
    let checkout = Checkout::new();
    checkout.write("project/AGENTS.md", KEPT);
    let (output, system) = checkout.run(&[]).await;
    assert!(system.contains(KEPT), "{system}");
    let session: Value = serde_json::from_slice(&output.stdout).unwrap();
    let session = session["session"].as_str().unwrap();
    fs::remove_file(checkout.base.join("project/AGENTS.md")).unwrap();
    checkout.link("../outside.md", "project/AGENTS.md");
    let server = provider().await;
    let mut resume = checkout.command(&server.uri(), "sessions");
    resume.args(["resume", session, "--prompt", "Hello again."]);
    let output = resume.output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(first(&server).await["system"].to_string(), system);
}
