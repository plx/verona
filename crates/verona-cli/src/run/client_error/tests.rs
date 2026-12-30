use std::fs;

use anyhow::{Error, Result};
use tempfile::TempDir;
use verona_catalog::{model::Catalog, overrides::Overrides};
use verona_config::{layer::LayerData, load::Config, schema::Schema};
use verona_types::{AbsolutePath, error::ErrorChain};

use super::*;
use crate::settings;

/// In each path and each wrong value here. No client may get it.
const PRIVATE: &str = "fixture-secret";

fn secret() -> PathBuf {
    Path::new("/home/ada").join(PRIVATE)
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

/// Checks what a client reads about `error`, which holds something private,
/// and the path that the log gets.
#[track_caller]
fn check(error: impl Into<Error>, text: &str, path: Option<PathBuf>) {
    check_hidden(
        error,
        text,
        path.map(|path| Hidden { path, layer: None }).as_ref(),
    );
}

/// As `check`, for an error about a configuration file.
#[track_caller]
fn check_file(error: impl Into<Error>, text: &str, layer: Layer) {
    let path = secret();
    let layer = Some(layer);
    check_hidden(error, text, Some(&Hidden { path, layer }));
}

#[track_caller]
fn check_hidden(error: impl Into<Error>, text: &str, hidden: Option<&Hidden>) {
    let error = error.into();
    let whole = format!("{error:#}");
    assert!(whole.contains(PRIVATE), "nothing to hide: {whole}");
    let described = describe(&error);
    assert_eq!(described.text, text, "{whole}");
    assert_eq!(described.hidden.as_ref(), hidden, "{whole}");
}

/// The settings of a user whose file holds `text`.
fn user(text: &str) -> Config {
    let layer = LayerData::from_toml(Layer::User, secret(), text).expect("TOML");
    Config::from_layers(Schema::builtin(), vec![layer]).expect("valid sections")
}

fn root(dir: &TempDir) -> AbsolutePath {
    let path = dir.path().canonicalize().expect("the directory");
    path.try_into().expect("an absolute path")
}

/// Checks the error of `read`, a reader of the user's file, which holds `text`.
#[track_caller]
fn check_setting<T>(text: &str, read: impl FnOnce(&Config) -> Result<T>, message: &str) {
    let error = read(&user(text)).map(drop).expect_err("a wrong setting");
    check_file(error, message, Layer::User);
}

#[test]
fn each_reader_of_a_setting_names_the_kind_of_the_file_and_the_line() {
    let dir = tempfile::tempdir().expect("directory");
    let cwd = root(&dir);
    let rules =
        |config: &Config| settings::validate_permissions(config, config, cwd.as_path(), None);
    check_setting(
        "\npermissions.skill_grants = [{ manifest = '/a', allow = 'fixture-secret(' }]",
        |config| settings::skill_grants(config, &cwd),
        "the user configuration file, line 2, column 13: key \
         `permissions.skill_grants`: invalid allow list: permissions.allow[0]: \
         expected a closing parenthesis and balanced quoting",
    );
    check_setting(
        "[lsp.servers.a]\ncommand = 'a'\nlanguages.b = ['.fixture-secret']",
        |config| Ok(verona_lsp::registry::Registry::from_config(config)?),
        "the user configuration file, line 1, column 6: key `lsp.servers`: invalid value",
    );
    check_setting(
        "[[hooks.handlers]]\nname = 'a'\ntype = 'command'\npoint = 'before_tool'\n\
         command = ' '\nargs = ['fixture-secret']\ntimeout_secs = 1",
        |config| settings::hooks(config, config, &cwd),
        "the user configuration file, line 1, column 9: key `hooks.handlers`: \
         cannot register handler `a`: invalid hook command or arguments",
    );
    check_setting(
        "[roles.a]\nfallback = 'a'",
        |config| Ok(verona_roles::config::load_roles(config)?),
        "the user configuration file, line 2, column 1: key `roles.a.fallback`: \
         role fallbacks form a cycle: a -> a",
    );
    check_setting(
        "permissions.rules = [{ effect = 'deny', tool = { glob = '/fixture-secret/{' } }]",
        rules,
        "checking permissions.rules[0] from the user configuration file, line 1, \
         column 13: rule 0 of the user rules has an invalid glob",
    );
    check_setting(
        "permissions.rules = [{ effect = 'fixture-secret', tool = { name = 'a' } }]",
        rules,
        "reading permissions.rules from the user configuration file, line 1, \
         column 13: rule 0 of the user rules: invalid value, expected one of \
         `allow`, `ask`, `deny`\nin `effect`",
    );
    check_setting(
        "permissions.deny = 'fixture-secret'",
        rules,
        "reading permissions.deny from the user configuration file, line 1, \
         column 13: invalid value, expected a sequence",
    );
    check_setting(
        "permissions.deny = ['fixture-secret(']",
        rules,
        "importing permissions.deny from the user configuration file, line 1, \
         column 13: permissions.deny[0]: expected a closing parenthesis and \
         balanced quoting",
    );
    check_setting(
        "decision.shadow = 'fixture-secret'",
        |config| Ok(verona_core::decisions::shadow::Config::local_rules(config)?),
        "the user configuration file, line 1, column 10: key `decision.shadow`: \
         invalid value, expected a table",
    );
}

// Another system refuses the sandbox before it looks at the worker.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_sandbox_that_cannot_open_names_the_kind_of_the_file_and_no_worker() {
    let dir = tempfile::tempdir().expect("directory");
    let cwd = root(&dir);
    check_setting(
        "sandbox.enabled = true\nsandbox.worker = 'fixture-secret'",
        |config| settings::sandbox(config, cwd.as_path()),
        "checking host [sandbox] from the user configuration file, line 2, \
         column 9: sandbox.worker must be an absolute path",
    );
    check_setting(
        "sandbox.enabled = true\nsandbox.worker = '/fixture-secret'",
        |config| settings::sandbox(config, cwd.as_path()),
        "checking host [sandbox] from the user configuration file, line 2, \
         column 9: sandbox.worker path check failed: No such file or directory \
         (os error 2)",
    );
}

#[test]
fn a_manifest_that_cannot_be_read_is_named_without_its_directory() {
    let dir = tempfile::tempdir().expect("directory");
    let manifest = dir.path().join(PRIVATE).join(".mcp.json");
    fs::create_dir_all(&manifest).expect("a directory in the place of the file");
    let cwd = root(&dir);
    let checkout = verona_instructions::config_root(&cwd).expect("the config root");
    let result = verona_mcp::config::Servers::discover(
        &user(""),
        &checkout,
        dir.path(),
        true,
        Some(&manifest),
        &verona_credentials::environment::SecretEnvironment::default(),
    );
    check(
        result.map(drop).expect_err("not a file"),
        "reading MCP manifest .mcp.json: not a regular file",
        Some(manifest),
    );
}

#[test]
fn an_invalid_manifest_is_located_without_its_directory_or_content() {
    let dir = tempfile::tempdir().expect("directory");
    let manifest = dir.path().join(PRIVATE).join(".claude.json");
    fs::create_dir_all(manifest.parent().expect("a directory")).expect("the directory");
    let cwd = root(&dir);
    let checkout = verona_instructions::config_root(&cwd).expect("the config root");
    for (content, reason) in [
        (
            format!("{{\n\"mcpServers\": {PRIVATE}\n}}").into_bytes(),
            "invalid MCP JSON on line 2",
        ),
        (
            [PRIVATE.as_bytes(), b"\xff"].concat(),
            "the file is not UTF-8: invalid utf-8 sequence of 1 bytes from index 14",
        ),
    ] {
        fs::write(&manifest, content).expect("the state file");
        let result = verona_mcp::config::Servers::discover(
            &user(""),
            &checkout,
            dir.path(),
            true,
            Some(&manifest),
            &verona_credentials::environment::SecretEnvironment::default(),
        );
        check(
            result.map(drop).expect_err("not a manifest"),
            &format!("reading MCP manifest .claude.json: {reason}"),
            Some(manifest.clone()),
        );
    }
}

#[test]
fn an_invalid_mcp_server_is_located_without_the_path_of_the_file() {
    let dir = tempfile::tempdir().expect("directory");
    let cwd = root(&dir);
    let discover = |config: &Config, state: Option<&Path>| {
        let checkout = verona_instructions::config_root(&cwd)?;
        let secrets = verona_credentials::environment::SecretEnvironment::default();
        let servers = verona_mcp::config::Servers::discover(
            config,
            &checkout,
            dir.path(),
            false,
            state,
            &secrets,
        );
        Ok(servers?)
    };
    let url = "https://a:fixture-secret@example.invalid";
    let rule = "endpoint must not include a user name or password";
    check_setting(
        &format!("\nmcp.servers.lab.url = '{url}'"),
        |config| discover(config, None),
        &format!(
            "the user configuration file, line 2, column 17: invalid MCP server \
             setting mcp.servers.lab.url: {rule}"
        ),
    );
    check_setting(
        "mcp.servers = 'fixture-secret'",
        |config| discover(config, None),
        "the user configuration file, line 1, column 5: key `mcp.servers`: \
         expected a table of servers",
    );
    let state = dir.path().join(PRIVATE).join(".claude.json");
    fs::create_dir(dir.path().join(PRIVATE)).expect("directory");
    let declared = serde_json::json!({"mcpServers": {"lab": {"url": url}}});
    fs::write(&state, declared.to_string()).expect("state file");
    check(
        discover(&user(""), Some(&state)).expect_err("a wrong URL"),
        &format!(".claude.json: invalid MCP server setting mcpServers.lab.url: {rule}"),
        Some(state),
    );
}

#[test]
fn a_claude_settings_file_is_named_without_its_directory() {
    let dir = tempfile::tempdir().expect("directory");
    let cwd = root(&dir);
    let home = dir.path().join(PRIVATE);
    fs::create_dir(&home).expect("directory");
    let file = home.join("settings.json");
    fs::write(&file, r#"{"hooks":{"Stop":"fixture-secret"}}"#).expect("settings");
    let checkout = verona_instructions::config_root(&cwd).expect("the config root");
    let hooks = verona_hooks::config::load(&user(""), cwd.as_path(), &checkout, true, Some(&home));
    check(
        hooks.map(drop).expect_err("not valid"),
        "cannot import user Claude hooks from settings.json: `hooks.Stop`: \
         expected an array of groups",
        Some(file),
    );
}

#[tokio::test]
async fn an_mcp_server_that_cannot_be_reached_is_named_without_its_address() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let address = closed.local_addr().expect("the address").to_string();
    drop(closed);
    let dir = tempfile::tempdir().expect("directory");
    let checkout = verona_instructions::config_root(&root(&dir)).expect("the config root");
    let servers = verona_mcp::config::Servers::discover(
        &user(&format!("[mcp.servers.docs]\nurl = 'http://{address}/mcp'")),
        &checkout,
        dir.path(),
        false,
        None,
        &verona_credentials::environment::SecretEnvironment::default(),
    )
    .expect("a valid declaration");
    let mut tools = verona_tools::registry::ToolRegistry::new();
    let error = servers
        .attach(&mut tools, std::time::Duration::from_secs(20))
        .await
        .expect_err("nothing listens");
    let error = Error::new(error);
    let whole = format!("{error:#}");
    assert!(whole.contains(&address), "nothing to hide: {whole}");
    let text = describe(&error).text;
    assert!(!text.contains(&address) && !text.contains("://"), "{text}");
    assert!(text.starts_with("starting MCP server docs: "), "{text}");
    assert!(text.contains("Connection refused"), "{text}");
}

#[test]
fn an_error_about_a_directory_or_a_program_has_no_path() {
    let path = secret();
    let resolve = || DiscoverError::Resolve {
        path: secret(),
        source: denied(),
    };
    let spawn = || ProcessError::Spawn {
        program: secret().join("worker").into(),
        source: denied(),
    };
    let missing = || EnvError::NotFound { path: secret() };
    let directory = "cannot resolve a directory of the project: permission denied";
    let worker = "failed to start worker: permission denied";
    let workspace = "cannot use the working directory";
    for (error, text, hidden) in [
        (
            Error::new(PathsError::Io {
                action: "read Git metadata",
                path: path.clone(),
                source: denied(),
            }),
            "cannot read Git metadata: permission denied",
            Some(path.clone()),
        ),
        (resolve().into(), directory, Some(path.clone())),
        (
            DiscoverError::GitLookup {
                dir: path.clone(),
                source: denied(),
            }
            .into(),
            "cannot tell whether a directory is the root of a Git repository: \
             permission denied",
            Some(path.clone()),
        ),
        (
            InstructionError::Load(resolve().into()).into(),
            directory,
            Some(path.clone()),
        ),
        (missing().into(), workspace, Some(path.clone())),
        (
            InstructionError::Root(missing()).into(),
            workspace,
            Some(path.clone()),
        ),
        (
            InstructionError::Rules(MatcherError::RelativeBase {
                anchor: verona_permissions::rule::PathAnchor::Home,
                path: path.clone(),
            })
            .into(),
            "the home directory is not absolute",
            Some(path.clone()),
        ),
        (
            InstructionError::Paths(PathPolicyError::Root {
                path: path.clone(),
                source: denied(),
            })
            .into(),
            "could not protect the execution roots",
            None,
        ),
        // How the probe of the sandbox reports a worker that does not start.
        (
            Error::new(io::Error::other(spawn())).context("opening the shell sandbox"),
            &format!("opening the shell sandbox: {worker}"),
            Some(path.join("worker")),
        ),
        (
            EnvError::Process(spawn()).into(),
            worker,
            Some(path.join("worker")),
        ),
        (
            ManagerError::Registry(RegistryError::Missing(path.join("server"))).into(),
            "language server server not found",
            Some(path.join("server")),
        ),
        (
            InitError::OpenFile {
                path: path.clone(),
                source: denied(),
            }
            .into(),
            "cannot open the log file: permission denied",
            Some(path),
        ),
    ] {
        check(error, text, hidden);
    }
}

#[test]
fn an_error_that_wraps_the_one_of_the_loader_hides_the_same() {
    let loader = || ConfigError::Io {
        layer: Layer::Personal,
        path: secret(),
        source: denied(),
    };
    let roles = || RolesConfigError::Config(loader());
    for error in [
        Error::new(loader()),
        roles().into(),
        RoleError::Config(loader()).into(),
        RoleError::Definitions(roles()).into(),
        RoleError::Settings(SettingsError::Config(loader())).into(),
        SettingsError::Roles(roles()).into(),
        ConsultationError::Settings(loader()).into(),
        ConsultationError::Roles(roles()).into(),
        HookSettingsError::from(loader()).into(),
        SkillGrantsError::Config(loader()).into(),
        ServersError::Settings(loader()).into(),
        RegistryError::Config(loader()).into(),
        ManagerError::Registry(RegistryError::Config(loader())).into(),
    ] {
        check_file(
            error,
            "could not read the personal configuration file: permission denied",
            Layer::Personal,
        );
    }
}

#[test]
fn a_change_to_the_model_catalog_is_not_quoted() {
    let limits = r#"{ "context": 10, "output": "fixture-secret" }"#;
    let model = |entry| format!(r#"{{ "a": {{ "models": {{ "b": {entry} }} }} }}"#);
    let wrong = model(format!(r#"{{ "limit": {limits} }}"#));
    let price = r#"{ "limit": { "context": 2, "output": 1 }, "cost": { "input": -417 } }"#;
    let price = model(price.into());
    for (text, reason) in [
        (
            wrong.as_str(),
            "model a/b is invalid: invalid value, expected u64",
        ),
        (
            r#"{ "a": { "models": "fixture-secret" } }"#,
            "provider a is invalid: invalid value, expected a table",
        ),
        (
            price.as_str(),
            "model a/b is invalid: expected a finite, non-negative number of US \
             dollars per million tokens",
        ),
        // A reason without a value stays.
        (
            "{",
            "catalog JSON is invalid: EOF while parsing an object at line 1 column 1",
        ),
    ] {
        let source = Overrides::from_json(text)
            .and_then(|overrides| overrides.apply(&Catalog::default()))
            .map(drop)
            .expect_err("not valid");
        let file = secret();
        let described = describe(&LoadError::Overrides { file, source }.into());
        let expected =
            format!("cannot use the model catalog overrides in the user's models.json: {reason}");
        assert_eq!(described.text, expected);
        let path = secret();
        assert_eq!(described.hidden, Some(Hidden { path, layer: None }));
    }
}

#[test]
fn a_record_that_is_no_json_is_not_quoted() {
    let error = serde_json::from_value::<u8>(PRIVATE.into()).expect_err("a string");
    let text = "the JSON of a saved record is not valid";
    check(io::Error::other(error), text, None);
}

#[test]
fn a_recorded_configuration_that_is_no_toml_is_not_quoted() {
    let error = toml::from_str::<toml::Table>("a = fixture-secret").expect_err("no value");
    let text = "the recorded configuration could not be decoded";
    check(SettingsError::DecodeLayer(error), text, None);
}

#[test]
fn any_other_error_shows_its_whole_chain() {
    let error = Error::new(LayoutError::Io {
        action: "read the sessions directory",
        path: secret(),
        source: denied(),
    });
    let error = error.context("opening the project");
    let whole = "opening the project: cannot read the sessions directory: permission denied";
    let described = describe(&error);
    assert_eq!(described.text, whole);
    assert_eq!(ErrorChain::new(error.as_ref()).to_string(), whole);
    // The store's message has no path, and the log still gets it.
    let path = secret();
    assert_eq!(described.hidden, Some(Hidden { path, layer: None }));
}
