//! A client hears what is wrong with the host's setup, and in which kind of
//! file, without a path or a value. The log and the commands name the file
//! (#1476). The ACP test is in `acp_setup_errors.rs`.
use super::{Fixture, setup_warnings, start_client};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_types::secret::REDACTED;

/// In each wrong value. No client may get it.
const PRIVATE: &str = "private-value";

/// A file that stops a session from opening.
pub(crate) struct Fault {
    file: PathBuf,
    /// `None` makes the file a directory, which not even root can read.
    text: Option<String>,
    /// The whole message for a client.
    pub(crate) message: &'static str,
}

impl Fault {
    fn new(file: PathBuf, text: Option<&str>, message: &'static str) -> Self {
        let text = text.map(str::to_owned);
        Self {
            file,
            text,
            message,
        }
    }

    pub(crate) fn apply(&self) {
        fs::create_dir_all(self.file.parent().expect("a directory")).expect("directory");
        match &self.text {
            Some(text) => fs::write(&self.file, text).expect("write the file"),
            None => fs::create_dir(&self.file).expect("make a directory"),
        }
    }

    pub(crate) fn repair(&self) {
        match &self.text {
            Some(_) => fs::remove_file(&self.file).expect("remove the file"),
            None => fs::remove_dir(&self.file).expect("remove the directory"),
        }
    }

    /// The end of the file's path as the commands print it. macOS can spell the
    /// way to the temporary directory in two ways.
    fn path(&self, fixture: &Fixture) -> String {
        let below = self.file.strip_prefix(&fixture.root).expect("a fixture");
        let path = Path::new(fixture.root.file_name().expect("a name")).join(below);
        path.to_str().expect("UTF-8").to_owned()
    }
}

/// The faults that every client is told about in the same words.
pub(crate) fn faults(fixture: &Fixture) -> Vec<Fault> {
    let layout = StorageLayout::under_home(fixture.root.join("home"));
    let project = ProjectIdentity::resolve(&fixture.root).expect("the project");
    let user = layout.user_file();
    let checkout = fixture.root.join(".verona");
    vec![
        Fault::new(
            user.clone(),
            Some("[editing]\ndefault = 'private-value\n"),
            "the user configuration file, line 2, column 25: invalid literal \
             string, expected `'`",
        ),
        Fault::new(
            user.clone(),
            None,
            "could not read the user configuration file: Is a directory (os \
             error 21)",
        ),
        Fault::new(
            checkout.join("config.toml"),
            Some("[permissions]\ndefault_mode = 'private-value'\n"),
            "the project configuration file, line 2, column 1: key \
             `permissions.default_mode`: expected one of `plan`, `default`, \
             `accept-edits`, `bypass`",
        ),
        Fault::new(
            layout.personal_file(&project),
            Some("\n[instructions]\nnested = 'private-value'\n"),
            "the personal configuration file, line 3, column 1: key \
             `instructions.nested`: invalid value, expected a boolean",
        ),
        Fault::new(
            checkout.join("config.local.toml"),
            Some("[roles.main]\nfallback = 'private-value'\n"),
            "the checkout-local configuration file, line 2, column 1: key \
             `roles.main.fallback`: role `main` falls back to a role that is \
             not defined",
        ),
        Fault::new(
            user.clone(),
            Some("[[permissions.rules]]\neffect = 'deny'\ntool = { glob = '{private-value' }\n"),
            "checking permissions.rules[0] from the user configuration file, \
             line 1, column 15: rule 0 of the user rules has an invalid glob",
        ),
        Fault::new(
            user.clone(),
            Some("permissions.allow = ['private-value(']\n"),
            "importing permissions.allow from the user configuration file, \
             line 1, column 13: permissions.allow[0]: expected a closing \
             parenthesis and balanced quoting",
        ),
        Fault::new(
            user,
            Some(
                "[chat_completions.lab]\nbase_url = 'http://127.0.0.1:1/v1'\n\
                 headers = { 'bad name' = 'private-value' }\n",
            ),
            "the user configuration file, line 3, column 1: key \
             `chat_completions.lab.headers`: invalid or reserved Chat \
             Completions header",
        ),
        Fault::new(
            layout.user_file(),
            Some("[mcp.servers.lab]\nurl = 'https://a:private-value@example.invalid'\n"),
            "the user configuration file, line 2, column 1: invalid MCP server \
             setting mcp.servers.lab.url: endpoint must not include a user name \
             or password",
        ),
        Fault::new(
            fixture.root.join("user/.claude.json"),
            Some(r#"{"mcpServers":{"lab":{"command":"a","enabled":"private-value"}}}"#),
            ".claude.json: invalid MCP server setting mcpServers.lab.enabled: \
             enablement must be a boolean",
        ),
        Fault::new(
            fixture.root.join("user/.claude/settings.json"),
            Some(r#"{"hooks":{"Stop":"private-value"}}"#),
            "cannot import user Claude hooks from settings.json: `hooks.Stop`: \
             expected an array of groups",
        ),
        Fault::new(
            fixture.root.join(".git/config"),
            None,
            "cannot read Git metadata: Is a directory (os error 21)",
        ),
    ]
}

/// Checks that `text`, which left the host, has no path and no value.
pub(crate) fn check_public(fixture: &Fixture, text: &str) {
    // The name of the temporary directory is in every path of the fixture,
    // however the system spells the way to it.
    let root = fixture.root.file_name().expect("a name");
    assert!(!text.contains(root.to_str().expect("UTF-8")), "{text}");
    assert!(!text.contains(PRIVATE), "{text}");
}

#[tokio::test]
async fn a_client_hears_what_is_wrong_with_the_setup_and_the_commands_name_the_file() {
    let fixture = Fixture::new();
    // Finds the project's Git metadata, which a fault breaks later.
    fs::create_dir(fixture.root.join(".git")).expect("Git directory");
    let mut command = fixture.subcommand("http://127.0.0.1:1", "serve");
    let (child, mut client) = start_client(command.arg("--log-format=json"));
    client.initialize().await;
    let mut id = 1;
    let faults = faults(&fixture);
    for fault in &faults {
        fault.apply();
        id += 1;
        let start = json!({"command_id":format!("start-{id}")});
        client.send(id, "session/start_session", start).await;
        let reply = client.reply(id).await;
        check_public(&fixture, &reply.to_string());
        let error = &reply["error"]["data"]["error"];
        assert_eq!(error["kind"], "internal", "{reply}");
        assert_eq!(error["message"], fault.message, "{reply}");

        let mut run = fixture.command("http://127.0.0.1:1");
        let mut doctor = fixture.subcommand("http://127.0.0.1:1", "doctor");
        for command in [run.arg("Hello."), &mut doctor] {
            let output = command.output().await.expect("run the command");
            let shown = [output.stdout, output.stderr].concat();
            let shown = String::from_utf8_lossy(&shown);
            assert!(!output.status.success(), "{shown}");
            let path = fault.path(&fixture);
            assert!(shown.contains(&path), "{path}: {shown}");
        }
        fault.repair();
    }
    id += 1;
    let start = json!({"command_id":"start"});
    client.send(id, "session/start_session", start).await;
    let opened = client.until(|n| n["id"] == id).await;
    assert!(opened["result"]["session"].is_string(), "{opened}");

    drop(client);
    let output = super::timeout(super::DEADLINE, child.wait_with_output())
        .await
        .expect("the server exits")
        .expect("wait");
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stderr).expect("UTF-8");
    // A log can leave the host too, so the path is a private field there. The
    // kind of the file is not, and doctor names the file.
    check_public(&fixture, &log);
    let layers = [
        "user", "user", "project", "personal", "local", "user", "user", "user", "user", "none",
        "none", "none",
    ];
    assert_eq!(setup_warnings(&log), layers.map(could_not_open), "{log}");
}

/// The complete fields of the warning about an open that failed because of a
/// file of `layer`.
pub(super) fn could_not_open(layer: &str) -> Value {
    json!({
        "message": "a client could not open a session; run `verona doctor` for details",
        "layer": layer,
        "path": REDACTED,
        "reason": REDACTED,
    })
}

/// A table that lacks a brace is read as the name of a profile.
#[tokio::test]
async fn text_that_is_no_profile_name_stays_out_of_every_error() {
    let table = "{mcp={servers={lab={command='a',env={TOKEN='private-value'}}}}";
    let left_out = "key `profile`: unknown configuration profile. The value is left out, \
                    because it can hold more than a name";
    let named = "key `profiles.fats`: unknown configuration profile";
    let flag = "command-line overrides (flags layer)";
    let variable = "environment variable VERONA_PROFILE (env layer)";
    let fixture = Fixture::new();
    for (value, in_flag, message, at_doctor) in [
        (
            table,
            true,
            format!("{flag}: {left_out}"),
            format!("Invalid value for profile at {flag}."),
        ),
        (
            table,
            false,
            format!("{variable}: {left_out}"),
            format!("Invalid value for profile at {variable}."),
        ),
        (
            "fats",
            true,
            named.to_owned(),
            "Invalid value for profiles.fats.".to_owned(),
        ),
    ] {
        let command = |args: &[&str]| {
            let mut command = fixture.subcommand("http://127.0.0.1:1", args[0]);
            command.args(&args[1..]);
            if in_flag {
                command.args(["-c", &format!("profile={value}")]);
            } else {
                command.env("VERONA_PROFILE", value);
            }
            command
        };

        let (child, mut client) = start_client(&mut command(&["serve", "--log-format=json"]));
        client.initialize().await;
        client
            .send(2, "session/start_session", json!({"command_id":"start"}))
            .await;
        let reply = client.reply(2).await;
        check_public(&fixture, &reply.to_string());
        assert_eq!(reply["error"]["data"]["error"]["message"], message);
        drop(client);
        let output = super::timeout(super::DEADLINE, child.wait_with_output())
            .await
            .expect("the server exits")
            .expect("wait");
        check_public(&fixture, &String::from_utf8_lossy(&output.stderr));

        for (args, expected) in [
            (["run", "Hello."].as_slice(), &message),
            (&["config", "validate"], &message),
            (&["config", "validate", "--json"], &message),
            (&["config", "show"], &message),
            (&["doctor"], &at_doctor),
            (&["doctor", "--json"], &at_doctor),
        ] {
            let output = command(args).output().await.expect("run the command");
            let shown = [output.stdout, output.stderr].concat();
            let shown = String::from_utf8_lossy(&shown);
            assert!(!output.status.success(), "{args:?}: {shown}");
            assert!(shown.contains(expected), "{args:?}: {shown}");
            assert!(!shown.contains(PRIVATE), "{args:?}: {shown}");
        }
    }
}
