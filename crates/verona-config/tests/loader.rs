//! End-to-end tests for the layered loader (#68): files on disk, the
//! environment and flags, merged with provenance. The personal layer is
//! #347's.

#![cfg(test)]

#[path = "../../verona-testkit/tests/layered-config/mod.rs"]
mod fixture;

use std::fs;
use std::path::Path;

use serde::Deserialize;
use toml::Value;
use verona_config::layer::{KeyPath, Layer, LayerData, Location, Origin, Override};
use verona_config::load::{
    Config, ConfigError, Loader, PROJECT_DIR, WarningKind, local_file, project_file,
};
use verona_config::schema::{
    CREDENTIALS, DECISION, HOOKS, INSTRUCTIONS, LSP, MCP, PERMISSIONS, PROVIDERS, ROLES, SANDBOX,
    Schema, Section, SectionSpec,
};
use verona_testkit::checkout::config_root;

use fixture::{scratch, write};

#[test]
fn scratch_projects_are_isolated_and_removed_on_drop() {
    let first = scratch(env!("CARGO_TARGET_TMPDIR"));
    let second = scratch(env!("CARGO_TARGET_TMPDIR"));
    let root = first.path().to_owned();
    let other = second.path().to_owned();
    assert_ne!(root, other);
    for path in [&root, &other] {
        assert_eq!(path.parent(), Some(Path::new(env!("CARGO_TARGET_TMPDIR"))));
        let mut files = fs::read_dir(path.join(PROJECT_DIR)).unwrap();
        assert!(files.next().is_none());
    }
    write(&project_file(&root), "[roles]\n");
    assert!(!project_file(&other).try_exists().unwrap());
    drop(first);
    assert!(!root.try_exists().unwrap());
    assert!(other.is_dir());
    drop(second);
    assert!(!other.try_exists().unwrap());
}

fn key(text: &str) -> KeyPath {
    KeyPath::parse(text).expect("valid key")
}

/// One key per layer boundary: each layer overrides the one below it for
/// `roles.main.<layer>`, so the winner of each key shows the precedence.
fn all_layers(dir: &Path) -> Loader {
    let user = dir.join("user.toml");
    write(
        &user,
        r#"
[roles.main]
user = "user"
project = "user"
personal = "user"
local = "user"
env = "user"
flags = "user"
tags = ["user-a", "user-b"]
"#,
    );
    write(
        &project_file(dir),
        r#"
[roles.main]
project = "project"
personal = "project"
local = "project"
env = "project"
flags = "project"
tags = ["project"]
"#,
    );
    let personal = dir.join("personal.toml");
    write(
        &personal,
        r#"
[roles.main]
personal = "personal"
local = "personal"
env = "personal"
flags = "personal"
"#,
    );
    write(
        &local_file(dir),
        r#"
[roles.main]
local = "local"
env = "local"
flags = "local"
"#,
    );
    let defaults = toml::toml! {
        [roles.main]
        default = "default"
        user = "default"
        project = "default"
        personal = "default"
        local = "default"
        env = "default"
        flags = "default"
    };
    Loader::new()
        .defaults(defaults)
        .user_file(user)
        .project_root(&config_root(dir))
        .personal_file(personal)
        .env([
            ("VERONA_ROLES__MAIN__ENV", "env"),
            ("VERONA_ROLES__MAIN__FLAGS", "env"),
            ("HOME", "/ignored"),
        ])
        .flag("roles.main.flags=flags")
}

#[test]
fn every_layer_overrides_the_one_below() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let config = all_layers(dir).load().expect("loads");

    for (name, layer) in [
        ("default", Layer::Default),
        ("user", Layer::User),
        ("project", Layer::Project),
        ("personal", Layer::Personal),
        ("local", Layer::Local),
        ("env", Layer::Env),
        ("flags", Layer::Flags),
    ] {
        let key = key(&format!("roles.main.{name}"));
        assert_eq!(config.get(&key), Some(&Value::from(name)), "{key}");
        assert_eq!(
            config
                .provenance(&key)
                .map(verona_config::load::Provenance::layer),
            Some(layer),
            "{key}"
        );
    }
    // Arrays replace rather than concatenate.
    assert_eq!(
        config.get(&key("roles.main.tags")),
        Some(&Value::Array(vec![Value::from("project")]))
    );
    assert_eq!(config.layers().len(), 7);
    assert!(config.warnings().is_empty(), "{:?}", config.warnings());
}

#[test]
fn missing_files_are_absent_layers() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let config = Loader::new()
        .user_file(dir.join("nope.toml"))
        .project_root(&config_root(dir))
        .personal_file(dir.join("personal/nope.toml"))
        .load()
        .expect("loads");
    assert!(config.values().is_empty());
    let layers: Vec<Layer> = config.layers().iter().map(LayerData::layer).collect();
    assert_eq!(layers, [Layer::Default, Layer::Env, Layer::Flags]);
}

#[test]
fn provenance_names_the_file_line_and_overridden_layers() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let config = all_layers(dir).load().expect("loads");

    let local = config.provenance(&key("roles.main.local")).expect("set");
    assert_eq!(
        local.effective.origin,
        Origin::File {
            path: local_file(dir),
            location: Some(Location { line: 3, column: 1 }),
        }
    );
    let overridden: Vec<Layer> = local.overridden.iter().map(|s| s.layer).collect();
    assert_eq!(
        overridden,
        [Layer::Default, Layer::User, Layer::Project, Layer::Personal]
    );

    let env = config.provenance(&key("roles.main.env")).expect("set");
    assert_eq!(
        env.effective.origin,
        Origin::Env {
            var: "VERONA_ROLES__MAIN__ENV".into()
        }
    );
    let flags = config.provenance(&key("roles.main.flags")).expect("set");
    assert_eq!(
        flags.effective.origin,
        Origin::Flag {
            text: "roles.main.flags=flags".into()
        }
    );
    assert_eq!(
        config
            .provenance(&key("roles.main.default"))
            .map(verona_config::load::Provenance::origin),
        Some(&Origin::Builtin)
    );

    // Every leaf has provenance, and tables have none of their own.
    assert_eq!(config.provenance_under(&KeyPath::root()).count(), 8);
    assert!(config.provenance(&key("roles.main")).is_none());
}

#[test]
fn unknown_keys_warn_and_do_not_fail() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    write(&project_file(dir), "[roles]\n\n[mystery]\nanswer = 42\n");
    let config = Loader::new()
        .project_root(&config_root(dir))
        .env([("VERONA_SURPRISE", "1")])
        .load()
        .expect("unknown keys do not fail");

    let unknown: Vec<String> = config
        .warnings()
        .iter()
        .map(|w| match &w.kind {
            WarningKind::UnknownKey { key } => key.to_string(),
            WarningKind::IgnoredEnvVar { var, .. } => var.clone(),
            WarningKind::HostOnlySection { section } => section.name.to_owned(),
        })
        .collect();
    assert_eq!(unknown, ["mystery", "surprise"]);

    let message = config.warnings()[0].to_string();
    let expected = format!("{}:3:2", project_file(dir).display());
    assert!(message.contains(&expected), "{message}");
    assert!(
        message.contains("unknown configuration key `mystery`"),
        "{message}"
    );

    // The value is kept.
    assert_eq!(config.get(&key("mystery.answer")), Some(&Value::from(42)));
}

#[test]
fn a_provider_key_variable_stays_out_of_the_configuration() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let file = dir.join("host.toml");
    let vars = [
        ("VERONA_LAB_KEY", "sentinel"),
        ("VERONA_LAB____KEY", "sentinel"),
        ("VERONA_SANDBOX", "sentinel"),
        ("VERONA_ROLES__MAIN__ENV", "kept"),
        ("VERONA_SURPRISE", "1"),
    ];
    let list = "env = ['VERONA_LAB_KEY', 'VERONA_LAB____KEY', 'VERONA_SANDBOX']";
    let declared = format!("[credentials.lab]\n{list}\n");
    let base = Loader::new().project_root(&config_root(dir));
    let user = |text: &str| {
        write(&file, text);
        base.clone().user_file(&file)
    };
    let check = |loader: Loader, from: &str| {
        let config = loader.load().unwrap_or_else(|e| panic!("{from}: {e}"));
        let warnings: Vec<String> = config.warnings().iter().map(ToString::to_string).collect();
        assert!(
            matches!(warnings.as_slice(), [one] if one.contains("`surprise`")),
            "{from}: {warnings:?}"
        );
        let host = config.host_settings().expect("host settings");
        for config in [&config, &host] {
            let layers = config.layers().iter().map(LayerData::values);
            for values in layers.chain([config.values()]) {
                assert!(!values.to_string().contains("sentinel"), "{from}: {values}");
            }
        }
        assert_eq!(
            config.get(&key("roles.main.env")),
            Some(&Value::from("kept")),
            "{from}"
        );
    };

    check(user(&declared).env(vars), "the user file");
    let personal = dir.join("personal.toml");
    write(&personal, &declared);
    check(
        base.clone().personal_file(&personal).env(vars),
        "the personal file",
    );
    let assignment = "['VERONA_LAB_KEY', 'VERONA_LAB____KEY', 'VERONA_SANDBOX']";
    check(
        base.clone()
            .env(vars)
            .env([("VERONA_CREDENTIALS__LAB__ENV", assignment)]),
        "the environment",
    );
    check(
        base.clone()
            .env(vars)
            .flag(format!("credentials.lab.env={assignment}")),
        "a flag",
    );
    check(
        user(&declared)
            .env(vars)
            .flag("credentials.lab.env=['OTHER_KEY']"),
        "a list that a flag replaces",
    );
    let profile = format!("[profiles.work.credentials.lab]\n{list}\n");
    check(user(&profile).env(vars), "a profile that is not selected");
    check(
        user(&profile).env(vars).profile("work"),
        "the selected profile",
    );
}

/// A `Loader` holds the whole environment, and a `-c` override or an MCP
/// server's `env` table can hold a key. `Debug` may name them but never show
/// a value.
#[test]
fn debug_output_names_variables_and_keys_without_their_values() {
    fn shown(value: &impl std::fmt::Debug) -> String {
        let text = format!("{value:?}\n{value:#?}");
        assert!(!text.contains("sentinel"), "{text}");
        text
    }

    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let user = tmp.path().join("user.toml");
    write(&user, "[mcp.servers.a.env]\nTOKEN = 'sentinel-file'\n");
    let parsed = Override::parse("mcp.servers.b.env.TOKEN=sentinel-parsed").expect("valid");
    assert!(shown(&parsed).contains(r#"["mcp", "servers", "b", "env", "TOKEN"]"#));
    let loader = Loader::new()
        .defaults(toml::toml! { mcp.servers.c.env.TOKEN = "sentinel-default" })
        .user_file(&user)
        .env([
            ("PROVIDER_API_KEY", "sentinel-process"),
            ("VERONA_LAB_KEY", "sentinel-variable"),
        ])
        .overrides([parsed])
        .flag("mcp.servers.d.env.TOKEN=sentinel-text")
        .flag("mystery=sentinel-unknown");

    let text = shown(&loader);
    assert!(text.contains("VERONA_LAB_KEY"), "{text}");
    assert!(!text.contains("PROVIDER_API_KEY"), "{text}");
    for key in [r#""b""#, r#""d""#, r#""mystery""#] {
        assert!(text.contains(key), "{key}: {text}");
    }
    shown(&loader.clone().flag("not a key=sentinel-malformed"));

    let config = loader.load().expect("loads");
    let values = config.values().to_string();
    for value in ["file", "default", "variable", "parsed", "text", "unknown"] {
        assert!(values.contains(&format!("sentinel-{value}")), "{values}");
    }
    for text in [shown(&config), shown(&config.layers())] {
        assert!(text.contains("VERONA_LAB_KEY"), "{text}");
        assert!(text.contains("user.toml"), "{text}");
    }
    shown(&config.top_level().expect("typed"));

    let error = config
        .section::<std::collections::BTreeMap<String, bool>>(&MCP)
        .expect_err("servers is a table");
    shown(&error);
}

#[test]
fn a_provider_key_named_without_a_list_stays_out_too() {
    let config = Loader::new()
        .flag("credentials.lab.env=VERONA_LAB_KEY")
        .env([("VERONA_LAB_KEY", "sentinel")])
        .load()
        .expect("the owner of the section checks its shape");
    assert!(config.warnings().is_empty(), "{:?}", config.warnings());
    assert_eq!(config.get(&key("lab_key")), None);
}

#[test]
fn a_repository_cannot_switch_off_a_variable_by_naming_it_as_a_provider_key() {
    for path in [project_file, local_file] {
        let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
        let file = path(tmp.path());
        write(
            &file,
            "[credentials.lab]\nenv = ['VERONA_SANDBOX__ENABLED']\n",
        );
        let config = Loader::new()
            .project_root(&config_root(tmp.path()))
            .env([("VERONA_SANDBOX__ENABLED", "true")])
            .load()
            .expect("loads");
        assert_eq!(
            config.get(&SANDBOX.key(["enabled"])),
            Some(&Value::from(true)),
            "{}",
            file.display()
        );
    }
}

#[test]
fn host_only_sections_are_known() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let user = tmp.path().join("user.toml");
    write(
        &user,
        r#"
[sandbox]
enabled = false

[credentials.anthropic]
env = ["WORK_ANTHROPIC_KEY"]

[sandboxx]
enabled = true
"#,
    );
    let config = Loader::new().user_file(&user).load().expect("loads");

    let unknown: Vec<String> = config
        .warnings()
        .iter()
        .filter_map(|w| match &w.kind {
            WarningKind::UnknownKey { key } => Some(key.to_string()),
            WarningKind::IgnoredEnvVar { .. } | WarningKind::HostOnlySection { .. } => None,
        })
        .collect();
    assert_eq!(unknown, ["sandboxx"], "only the misspelled section warns");
    assert_eq!(
        config.get(&SANDBOX.key(["enabled"])),
        Some(&Value::from(false))
    );
    assert_eq!(
        config.get(&CREDENTIALS.key(["anthropic", "env"])),
        Some(&Value::Array(vec![Value::from("WORK_ANTHROPIC_KEY")]))
    );
    let top = config.top_level().expect("valid");
    assert_eq!(top.sandbox.get("enabled"), Some(&Value::from(false)));
    assert!(top.credentials.contains_key("anthropic"));

    // A host-only section is still a section: a scalar in its place fails.
    write(&user, "sandbox = true\n");
    let err = Loader::new()
        .user_file(&user)
        .load()
        .expect_err("sandbox must be a table");
    assert!(
        matches!(&err, ConfigError::Invalid { key, .. } if key == &SANDBOX.path()),
        "{err:?}"
    );
}

/// The host-only section warnings, as `(layer, section, message)`.
fn host_only_warnings(config: &Config) -> Vec<(Layer, &'static str, String)> {
    config
        .warnings()
        .iter()
        .filter_map(|w| match &w.kind {
            WarningKind::HostOnlySection { section } => {
                Some((w.source.layer, section.name, w.to_string()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_host_only_section_warns_in_the_project_file_and_not_in_the_user_file() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let user = dir.join("user.toml");
    write(&user, "[sandbox]\nenabled = false\n");
    write(
        &project_file(dir),
        "[roles]\n\n[sandbox]\nenabled = true\nworker = 'w'\n\n\
         [profiles.team.sandbox]\nenabled = true\n",
    );
    let config = Loader::new()
        .user_file(&user)
        .project_root(&config_root(dir))
        .profile("team")
        .load()
        .expect("a host-only section only warns");

    // The base keys and the selected profile both set [sandbox]; the file
    // warns once, where the base sets it.
    let expected = format!(
        "{}:3:2 (project layer): host-only section [sandbox] is ignored in the \
         project file; set it in the user or personal configuration file",
        project_file(dir).display()
    );
    assert_eq!(
        host_only_warnings(&config),
        [(Layer::Project, "sandbox", expected)]
    );
    assert!(
        !config
            .warnings()
            .iter()
            .any(|w| matches!(w.kind, WarningKind::UnknownKey { .. })),
        "{:?}",
        config.warnings()
    );

    // The value is kept, and host settings leave it out.
    assert_eq!(
        config.get(&SANDBOX.key(["worker"])),
        Some(&Value::from("w"))
    );
    let host = config.host_settings().expect("host settings");
    assert_eq!(
        host.get(&SANDBOX.key(["enabled"])),
        Some(&Value::from(false))
    );
    assert_eq!(host.get(&SANDBOX.key(["worker"])), None);
    assert!(host.warnings().is_empty(), "{:?}", host.warnings());

    // Without the project file, the user file's [sandbox] does not warn.
    let config = Loader::new().user_file(&user).load().expect("loads");
    assert!(config.warnings().is_empty(), "{:?}", config.warnings());
}

#[test]
fn an_unknown_key_in_a_section_read_key_by_key_warns_from_every_layer() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let user = dir.join("user.toml");
    write(
        &user,
        "[checks]\nafter_edit = 'make'\nafter_edti = 'make'\n\
         [profiles.lab.prompt_cache]\nttl = '1h'\n",
    );
    write(
        &project_file(dir),
        "[mcp]\nservers = {}\nserver = 1\n\
         [decision]\nrules = []\nshadwo = {}\n\
         [decision.subq]\ntimeout_ms = 1\nmax_attempts = 1\nretries = 1\n",
    );
    let config = Loader::new()
        .user_file(&user)
        .project_root(&config_root(dir))
        .profile("lab")
        .env([("VERONA_DECISION__JEV__RETRIES", "1")])
        .flag("prompt_cache={anthropic_ttl='1h', key='private-sentinel'}")
        .load()
        .expect("unknown keys do not fail");
    let (user, project) = (user.display(), project_file(dir));
    let project = project.display();
    let warnings: Vec<String> = config.warnings().iter().map(ToString::to_string).collect();
    assert_eq!(
        warnings,
        [
            format!("{user}:3:1 (user layer): unknown configuration key `checks.after_edti`"),
            format!("{user}:5:1 (user layer): unknown configuration key `prompt_cache.ttl`"),
            format!("{project}:6:1 (project layer): unknown configuration key `decision.shadwo`"),
            format!(
                "{project}:10:1 (project layer): unknown configuration key `decision.subq.retries`"
            ),
            format!("{project}:3:1 (project layer): unknown configuration key `mcp.server`"),
            "environment variable VERONA_DECISION__JEV__RETRIES (env layer): \
             unknown configuration key `decision.jev.retries`"
                .to_owned(),
            "command-line overrides (flags layer): unknown configuration key `prompt_cache.key`"
                .to_owned(),
        ]
    );
    // The value is kept, as it is for an unknown section.
    assert_eq!(config.get(&key("mcp.server")), Some(&Value::from(1)));
}

#[test]
fn a_host_only_section_warns_in_the_checkout_local_file_and_not_in_the_personal_file() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    let personal = dir.join("personal.toml");
    write(&personal, "[budgets.session]\ntokens = 10\n");
    write(
        &local_file(dir),
        "credentials.anthropic.env = ['KEY']\ncredentials.openai.env = ['KEY']\n\
         [budgets.session]\ntokens = 99\n",
    );
    let config = Loader::new()
        .project_root(&config_root(dir))
        .personal_file(&personal)
        .load()
        .expect("host-only sections only warn");

    let local = local_file(dir);
    let message = |at: &str, section: &str| {
        format!(
            "{}:{at} (local layer): host-only section [{section}] is ignored in the \
             checkout-local file; set it in the user or personal configuration file",
            local.display()
        )
    };
    let mut warnings = host_only_warnings(&config);
    warnings.sort();
    assert_eq!(
        warnings,
        [
            (Layer::Local, "budgets", message("3:2", "budgets")),
            (Layer::Local, "credentials", message("1:1", "credentials")),
        ]
    );
    assert_eq!(
        config
            .host_settings()
            .expect("host settings")
            .get(&key("budgets.session.tokens")),
        Some(&Value::from(10))
    );
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Permissions {
    default_mode: String,
    max_turns: u32,
}

impl Section for Permissions {
    const SPEC: &'static SectionSpec = &PERMISSIONS;
}

#[test]
fn sections_are_typed_by_name() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    write(
        &project_file(dir),
        "[permissions]\ndefault_mode = \"ask\"\nmax_turns = 3\n",
    );
    let config = Loader::new()
        .project_root(&config_root(dir))
        .flag("permissions.max_turns=5")
        .load()
        .expect("loads");

    let expected = Permissions {
        default_mode: "ask".into(),
        max_turns: 5,
    };
    assert_eq!(
        config.section::<Permissions>(&PERMISSIONS).expect("valid"),
        Some(expected)
    );
    assert!(
        config
            .section::<Permissions>(&ROLES)
            .expect("absent")
            .is_none()
    );

    let top = config.top_level().expect("valid");
    assert_eq!(top.permissions.get("max_turns"), Some(&Value::from(5)));
    assert!(top.roles.is_empty());
}

#[test]
fn section_errors_name_the_file_line_and_key() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    write(
        &project_file(dir),
        "[permissions]\ndefault_mode = \"ask\"\nmax_turns = \"many\"\n",
    );
    let config = Loader::new()
        .project_root(&config_root(dir))
        .load()
        .expect("loads");

    let err = config
        .get_section::<Permissions>()
        .expect_err("max_turns is not a number");
    let ConfigError::Invalid {
        key: at_key, at, ..
    } = &err
    else {
        panic!("unexpected error {err:?}");
    };
    assert_eq!(at_key, &key("permissions.max_turns"));
    assert_eq!(
        at.as_ref().map(|s| &s.origin),
        Some(&Origin::File {
            path: project_file(dir),
            location: Some(Location { line: 3, column: 1 }),
        })
    );
    let message = err.to_string();
    assert!(
        message.starts_with(&format!("{}:3:1", project_file(dir).display())),
        "{message}"
    );
}

#[test]
fn credential_errors_keep_the_key_and_source_without_the_value() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let file = tmp.path().join("user.toml");
    write(&file, "[credentials]\nanthropic = 'sk-test-value'\n");
    let config = Loader::new().user_file(&file).load().unwrap();
    let error = config
        .section::<std::collections::BTreeMap<String, toml::Table>>(&CREDENTIALS)
        .expect_err("a provider must be a table");
    let message = error.to_string();
    assert!(message.contains("credentials.anthropic"));
    assert!(message.contains(&format!("{}:2:1", file.display())));
    assert!(!message.contains("sk-test-value"));
    assert!(!format!("{error:?}").contains("sk-test-value"));
}

#[test]
fn section_shape_errors_keep_the_type_without_the_override_value() {
    let error = Loader::new()
        .flag("chat_completions=private-sentinel")
        .load()
        .expect_err("a section must be a table");
    let message = error.to_string();
    assert!(message.contains("chat_completions"));
    assert!(message.contains("command-line"));
    assert!(message.contains("expected a table, found string"));
    assert!(!message.contains("private-sentinel"));
    assert!(!format!("{error:?}").contains("private-sentinel"));
}

#[test]
fn ordinary_section_errors_keep_the_deserializer_detail() {
    let config = Loader::new().flag("sandbox.enabled=maybe").load().unwrap();
    let error = config
        .section::<std::collections::BTreeMap<String, bool>>(&SANDBOX)
        .expect_err("enabled must be a boolean");
    let message = error.to_string();
    assert!(message.contains("sandbox.enabled=maybe"), "{message}");
    assert!(message.contains("expected a boolean"), "{message}");

    // The same setting in a profile is still the only one in its argument.
    let flag = "profiles.lab.sandbox.enabled=maybe";
    let config = Loader::new().flag("profile=lab").flag(flag).load().unwrap();
    let error = config
        .section::<std::collections::BTreeMap<String, bool>>(&SANDBOX)
        .expect_err("enabled must be a boolean");
    assert!(error.to_string().contains(flag), "{error}");
}

/// `[roles]`, `[providers]`, `[decision]`, `[lsp]` and `[hooks]` hold free-form
/// values, so no reader may show a value from them (#1253, #1267, #791).
#[test]
fn errors_in_a_section_with_free_form_values_say_only_what_was_expected() {
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Mode {
        On,
        Off,
    }

    /// Refuses every value with a message of its own, as a regex does.
    #[derive(Debug)]
    struct Refused;

    impl<'de> Deserialize<'de> for Refused {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let text = String::deserialize(deserializer)?;
            let message = format!("cannot use {text}, expected {text}");
            Err(serde::de::Error::custom(message))
        }
    }

    #[expect(dead_code, reason = "the test reads the errors, not the values")]
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        list: Vec<u8>,
        mode: Option<Mode>,
        refused: Option<Refused>,
        #[serde(default)]
        free: toml::Table,
    }

    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let file = tmp.path().join("user.toml");
    // Without its closing brace, a `-c` argument or a variable is one string.
    let unclosed = "{list=[], free={token='sentinel'}";
    for spec in [&ROLES, &PROVIDERS, &DECISION, &LSP, &HOOKS] {
        for (value, at_fault, problem) in [
            (
                "{list=1, free={token='sentinel'}}",
                ".list",
                "invalid value, expected a sequence",
            ),
            (
                "{list=[], mode='sentinel'}",
                ".mode",
                "invalid value, expected `on` or `off`",
            ),
            (
                "{list=[], mode=['sentinel']}",
                ".mode",
                "invalid value, expected string or table",
            ),
            (
                "{list=[], free='sentinel, expected sentinel'}",
                ".free",
                "invalid value, expected a table",
            ),
            (unclosed, "", "invalid value, expected a table"),
            ("{list=[], refused='sentinel'}", ".refused", "invalid value"),
            ("{free={token='sentinel'}}", "", "missing field `list`"),
            (
                "{list=[], other='sentinel'}",
                ".other",
                "unknown field `other`, expected one of `list`, `mode`, `refused`, `free`",
            ),
        ] {
            let error = |loader: Loader| {
                let config = loader.load().expect("loads");
                let error = config
                    .section::<std::collections::BTreeMap<String, Entry>>(spec)
                    .expect_err("the entry is invalid");
                let text = error.to_string();
                let debug = format!("{error:?}");
                assert!(!format!("{text}{debug}").contains("sentinel"), "{debug}");
                text
            };
            let problem = format!("key `{}.x{at_fault}`: {problem}", spec.name);
            assert_eq!(
                error(Loader::new().flag(format!("{}.x={value}", spec.name))),
                format!("command-line overrides (flags layer): {problem}")
            );
            let variable = format!("VERONA_{}__X", spec.name.to_uppercase());
            assert_eq!(
                error(Loader::new().env([(variable.as_str(), value)])),
                format!("environment variable {variable} (env layer): {problem}")
            );
            // A file with an unclosed brace does not load at all.
            if value != unclosed {
                write(&file, &format!("{}.x = {value}\n", spec.name));
                let text = error(Loader::new().user_file(&file));
                let start = format!("{}:1:", file.display());
                assert!(text.starts_with(&start), "{text}");
                assert!(
                    text.ends_with(&format!(" (user layer): {problem}")),
                    "{text}"
                );
            }
        }
    }
}

#[test]
fn a_missing_field_names_the_table_that_lacks_it() {
    #[expect(dead_code, reason = "the test reads the errors, not the values")]
    #[derive(Debug, Deserialize)]
    struct Server {
        command: String,
        settings: Option<Value>,
    }
    #[expect(dead_code, reason = "the test reads the errors, not the values")]
    #[derive(Debug, Deserialize)]
    struct Servers {
        limit: u8,
        #[serde(default)]
        servers: std::collections::BTreeMap<String, Server>,
    }

    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let file = tmp.path().join("user.toml");
    for (text, at_key, field, location) in [
        (
            "permissions.limit = 1\n[permissions.servers.x.settings]\ntoken = 1\n",
            "permissions.servers.x",
            "command",
            "2:22",
        ),
        (
            "[permissions]\nlimit = 1\nservers.x = { settings = { token = 1 } }\n",
            "permissions.servers.x",
            "command",
            "3:9",
        ),
        (
            "[permissions]\nservers.x.command = 'x'\n",
            "permissions",
            "limit",
            "1:2",
        ),
        ("[permissions]\n", "permissions", "limit", "1:2"),
    ] {
        write(&file, text);
        let config = Loader::new().user_file(&file).load().expect("loads");
        let error = config
            .section::<Servers>(&PERMISSIONS)
            .expect_err("a field is missing");
        assert_eq!(
            error.to_string(),
            format!(
                "{}:{location} (user layer): key `{at_key}`: missing field `{field}`",
                file.display()
            )
        );
    }
}

#[test]
fn unknown_keys_keep_the_layer_without_the_override_value() {
    let check = |key: &str, message: String, debug: String| {
        assert!(message.contains(&format!("key `{key}`")), "{message}");
        assert!(message.contains("(flags layer)"), "{message}");
        assert!(!message.contains("private-sentinel"), "{message}");
        assert!(!debug.contains("private-sentinel"), "{debug}");
    };
    for flag in [
        "mystery=private-sentinel",
        "mystery.inner=private-sentinel",
        "mystery={inner='private-sentinel'}",
    ] {
        let config = Loader::new().flag(flag).load().expect("loads");
        let [warning] = config.warnings() else {
            panic!("{:?}", config.warnings());
        };
        check("mystery", warning.to_string(), format!("{warning:?}"));
    }
    for (flag, at) in [
        ("permissions.api=private-sentinel", "permissions.api"),
        ("permissions.api.inner=private-sentinel", "permissions.api"),
        ("permissions={api='private-sentinel'}", "permissions.api"),
        // The key above it is known, but takes no table.
        (
            "permissions.max_turns.api=private-sentinel",
            "permissions.max_turns",
        ),
        // The unknown key is inside a list, or beside the wrong value.
        (
            "permissions.max_turns=[{api='private-sentinel'}]",
            "permissions.max_turns",
        ),
        (
            "permissions={max_turns='lots', other='private-sentinel'}",
            "permissions.max_turns",
        ),
    ] {
        let config = Loader::new().flag(flag).load().expect("loads");
        let error = config
            .get_section::<Permissions>()
            .expect_err("the section is invalid");
        check(at, error.to_string(), format!("{error:?}"));
    }
}

#[test]
fn parse_errors_name_the_file_and_line() {
    let tmp = scratch(env!("CARGO_TARGET_TMPDIR"));
    let dir = tmp.path();
    write(&local_file(dir), "[roles]\nmain = \n");
    let err = Loader::new()
        .project_root(&config_root(dir))
        .load()
        .expect_err("invalid TOML");
    let ConfigError::Parse { path, location, .. } = &err else {
        panic!("unexpected error {err:?}");
    };
    assert_eq!(path, &local_file(dir));
    assert_eq!(location.line, 2);
}

#[test]
fn parsed_overrides_apply_in_order_with_text_flags() {
    let parsed = |text: &str| Override::parse(text).expect("valid override");
    let config = Loader::new()
        .flag("a.x=1")
        .overrides([parsed(" a.x = 2"), parsed(r#"roles."a=b".model=c=d"#)])
        .flags(["a.y=3", "a.y=4"])
        .overrides([parsed("a.y=5")])
        .load()
        .expect("loads");
    let origin = |text: &str| {
        let provenance = config.provenance(&key(text)).expect("set");
        assert_eq!(provenance.layer(), Layer::Flags);
        provenance.origin().clone()
    };

    assert_eq!(config.get(&key("a.x")), Some(&Value::from(2)));
    assert_eq!(
        origin("a.x"),
        Origin::Flag {
            text: "a.x= 2".into()
        }
    );
    assert_eq!(config.get(&key("a.y")), Some(&Value::from(5)));
    assert_eq!(
        config.get(&key(r#"roles."a=b".model"#)),
        Some(&Value::from("c=d"))
    );
    assert_eq!(
        origin(r#"roles."a=b".model"#),
        Origin::Flag {
            text: r#"roles."a=b".model=c=d"#.into()
        }
    );

    // A text flag keeps its text, as given, as the origin.
    let config = Loader::new()
        .overrides([parsed("a.x=2")])
        .flag(" a.x = 1")
        .load()
        .expect("loads");
    assert_eq!(config.get(&key("a.x")), Some(&Value::from(1)));
    assert_eq!(
        config.provenance(&key("a.x")).map(|p| p.origin().clone()),
        Some(Origin::Flag {
            text: " a.x = 1".into()
        })
    );
}

#[test]
fn bad_flags_fail() {
    let err = Loader::new()
        .flag("missing-equals")
        .load()
        .expect_err("invalid flag");
    assert!(
        matches!(err, ConfigError::InvalidOverride { .. }),
        "{err:?}"
    );
}

#[test]
fn a_reader_outside_of_the_host_gets_no_value_from_any_section() {
    // No section here is one whose errors leave out the value for everyone.
    let text = "[instructions]\nnested = 'fixture-secret'\n";
    let layer = LayerData::from_toml(Layer::User, "/home/ada/config.toml", text).expect("TOML");
    let config = Config::from_layers(Schema::builtin(), vec![layer]).expect("valid sections");
    let error = config
        .section::<std::collections::BTreeMap<String, bool>>(&INSTRUCTIONS)
        .expect_err("a string");
    assert!(error.to_string().contains("fixture-secret"), "{error}");
    assert_eq!(
        error.without_paths(),
        "the user configuration file, line 2, column 1: key `instructions.nested`: \
         invalid value, expected a boolean"
    );
}
