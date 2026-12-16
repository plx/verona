//! End-to-end tests for loading roles from layered configuration (#78):
//! built-in defaults, a user file, and the project and local files on disk.

#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use verona_config::layer::{KeyPath, Layer, Location, Origin};
use verona_config::load::{ConfigError, Loader, local_file, project_file};
use verona_roles::config::{RolesConfig, RolesConfigError, load_roles};
use verona_roles::defaults::{BUILTIN_ROLES, builtin_table};
use verona_roles::prefs::{Effort, ModelId, ParamValue, ProviderId};
use verona_roles::resolve::{ModelInfo, Resolver};
use verona_roles::role::RoleId;

/// A fresh directory under Cargo's per-target temporary directory.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("verona-roles-config")
        .join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("clear scratch dir");
    }
    fs::create_dir_all(dir.join(".verona")).expect("create scratch dir");
    dir
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).expect("write config file");
}

fn role(id: &str) -> RoleId {
    RoleId::from(id)
}

fn provider(id: &str) -> ProviderId {
    ProviderId::from(id)
}

/// Built-in defaults in the shape of the shipped role data.
fn builtin() -> toml::Table {
    toml::toml! {
        [roles.main]
        description = "The core agent."
        requirements = { tools = true }

        [roles.utility]
        description = "Small jobs."
        fallback = "main"
        params = { max_output_tokens = 1024 }

        [roles.summarizer]
        description = "Summarizes a conversation."
        fallback = "utility"

        [providers.priority]
        global = ["anthropic", "openai"]

        [providers.anthropic]
        default = { model = "small-a" }

        [providers.anthropic.roles.main]
        model = "large-a"
        effort = "high"

        [providers.openai]
        default = { model = "small-o" }

        [providers.openai.roles.main]
        model = "large-o"
    }
}

fn loader(dir: &Path) -> Loader {
    Loader::new()
        .defaults(builtin())
        .user_file(dir.join("user.toml"))
        .project_root(dir)
}

#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic, so they are not mistaken for the error under test"
)]
fn load(dir: &Path) -> Result<RolesConfig, RolesConfigError> {
    let config = loader(dir).load().expect("config loads");
    load_roles(&config)
}

#[test]
fn built_in_roles_load_without_any_files() {
    let dir = scratch("builtin-only");
    let roles = load(&dir).expect("loads");
    let input = &roles.input;
    assert_eq!(
        input.roles.keys().cloned().collect::<Vec<_>>(),
        [role("main"), role("summarizer"), role("utility")]
    );
    assert_eq!(
        input.priority.global,
        [provider("anthropic"), provider("openai")]
    );
    assert!(input.overrides.is_empty());
    assert!(roles.warnings.is_empty(), "{:?}", roles.warnings);
}

#[test]
fn project_overrides_user_overrides_built_in() {
    let dir = scratch("layering");
    write(
        &dir.join("user.toml"),
        r#"
[roles.utility]
description = "Small jobs, my way."
fallback = "summarizer"

[roles.summarizer]
fallback = "main"

[providers.priority]
global = ["openai", "anthropic"]

[providers.anthropic.roles.main]
effort = "max"

[providers.anthropic.roles.utility]
model = "user-utility"
"#,
    );
    write(
        &project_file(&dir),
        r#"
[roles.utility]
fallback = "main"

[roles.reviewer]
description = "Reviews a diff."
fallback = "main"
requirements = { tools = true, min_context = 100000 }

[providers.priority]
global = ["anthropic"]
roles = { reviewer = ["openai"] }

[providers.openai.roles.reviewer]
model = "review-o"
effort = "xhigh"
"#,
    );
    write(
        &local_file(&dir),
        r#"
[providers.anthropic.roles.main]
model = "local-a"
"#,
    );

    let roles = load(&dir).expect("loads");
    assert!(roles.warnings.is_empty(), "{:?}", roles.warnings);
    let input = &roles.input;

    // A role's fields merge key by key: the project's fallback wins over the
    // user's, the user's description over the built-in one, and the built-in
    // params survive untouched.
    let utility = &input.roles[&role("utility")];
    assert_eq!(utility.fallback, Some(role("main")));
    assert_eq!(utility.description, "Small jobs, my way.");
    assert_eq!(
        utility.params.get("max_output_tokens"),
        Some(&ParamValue::Integer(1024))
    );

    // The user changed only the summarizer's fallback.
    let summarizer = &input.roles[&role("summarizer")];
    assert_eq!(summarizer.fallback, Some(role("main")));
    assert_eq!(summarizer.description, "Summarizes a conversation.");

    // A project role needs no code change.
    let reviewer = &input.roles[&role("reviewer")];
    assert!(reviewer.requirements.tools);
    assert_eq!(reviewer.requirements.min_context, Some(100_000));

    // Arrays replace: the project's global order wins outright.
    assert_eq!(input.priority.global, [provider("anthropic")]);
    assert_eq!(
        input.priority.roles[&role("reviewer")],
        [provider("openai")]
    );

    // Preferences merge field by field across every layer: the model is the
    // local file's, the effort the user's.
    let anthropic = &input.providers[&provider("anthropic")];
    let main = &anthropic.roles[&role("main")];
    assert_eq!(main.model, ModelId::from("local-a"));
    assert_eq!(main.effort, Some(Effort::Max));
    assert_eq!(
        anthropic.roles[&role("utility")].model,
        ModelId::from("user-utility")
    );
    assert_eq!(
        anthropic.default.as_ref().map(|d| d.model.clone()),
        Some(ModelId::from("small-a"))
    );
    let openai = &input.providers[&provider("openai")];
    assert_eq!(openai.roles[&role("reviewer")].effort, Some(Effort::Xhigh));
    assert_eq!(openai.roles[&role("main")].model, ModelId::from("large-o"));
}

#[test]
fn merged_input_drives_the_resolver() {
    let dir = scratch("resolve");
    write(
        &project_file(&dir),
        r#"
[roles.reviewer]
description = "Reviews a diff."
fallback = "main"

[providers.priority]
roles = { reviewer = ["openai", "anthropic"] }

[providers.openai.roles.reviewer]
model = "review-o"
"#,
    );
    let roles = load(&dir).expect("loads");

    let available: BTreeSet<ProviderId> = [provider("anthropic")].into();
    let tools = ModelInfo {
        tools: true,
        ..ModelInfo::default()
    };
    let catalog: BTreeMap<(ProviderId, ModelId), ModelInfo> = [
        ((provider("anthropic"), ModelId::from("large-a")), tools),
        ((provider("anthropic"), ModelId::from("small-a")), tools),
    ]
    .into();
    let resolver = Resolver::new(&roles.input, &available, &catalog);

    // OpenAI is first for the reviewer but has no credentials, so the
    // Anthropic default serves it.
    let reviewer = resolver.resolve(&role("reviewer")).expect("resolves");
    assert_eq!(reviewer.provider, provider("anthropic"));
    assert_eq!(reviewer.model, ModelId::from("small-a"));

    let summarizer = resolver.resolve(&role("summarizer")).expect("resolves");
    assert_eq!(summarizer.model, ModelId::from("small-a"));
    let main = resolver.resolve(&role("main")).expect("resolves");
    assert_eq!(main.model, ModelId::from("large-a"));
}

#[test]
fn unknown_fallback_names_the_file_line_and_key() {
    let dir = scratch("unknown-fallback");
    write(
        &project_file(&dir),
        r#"
[roles.reviewer]
description = "Reviews a diff."
fallback = "primary"
"#,
    );
    let err = load(&dir).expect_err("unknown fallback");
    let RolesConfigError::UnknownFallback {
        role: from,
        fallback,
        at,
    } = &err
    else {
        panic!("expected an unknown fallback, got {err}");
    };
    assert_eq!(from, &role("reviewer"));
    assert_eq!(fallback, &role("primary"));
    assert_eq!(
        err.key(),
        Some(KeyPath::new(["roles", "reviewer", "fallback"]))
    );
    let at = at.as_ref().expect("source is known");
    assert_eq!(at.layer, Layer::Project);
    assert_eq!(
        at.origin,
        Origin::File {
            path: project_file(&dir),
            location: Some(Location { line: 4, column: 1 }),
        }
    );

    let message = err.to_string();
    assert!(message.contains("config.toml:4:1"), "{message}");
    assert!(message.contains("roles.reviewer.fallback"), "{message}");
    assert!(message.contains("`primary`"), "{message}");
}

#[test]
fn fallback_cycle_across_layers_names_the_closing_key() {
    let dir = scratch("cycle");
    // The built-in chain is summarizer -> utility -> main; the user closes
    // it into a loop.
    write(
        &dir.join("user.toml"),
        "[roles.main]\nfallback = \"summarizer\"\n",
    );
    let err = load(&dir).expect_err("cycle");
    let RolesConfigError::FallbackCycle { cycle, at } = &err else {
        panic!("expected a cycle, got {err}");
    };
    assert_eq!(cycle, &[role("main"), role("summarizer"), role("utility")]);
    assert_eq!(
        err.key(),
        Some(KeyPath::new(["roles", "utility", "fallback"]))
    );
    assert_eq!(at.as_ref().map(|at| at.layer), Some(Layer::Default));
    assert!(
        err.to_string()
            .contains("main -> summarizer -> utility -> main"),
        "{err}"
    );
}

#[test]
fn schema_errors_name_the_file_and_key() {
    let dir = scratch("schema-error");
    write(
        &dir.join("user.toml"),
        r#"
[providers.anthropic.roles.main]
model = "large-a"
effort = "extreme"
"#,
    );
    let err = load(&dir).expect_err("bad effort");
    assert!(matches!(
        err,
        RolesConfigError::Config(ConfigError::Invalid { .. })
    ));
    assert_eq!(
        err.key(),
        Some(KeyPath::new([
            "providers",
            "anthropic",
            "roles",
            "main",
            "effort"
        ]))
    );
    let at = err.location().expect("location is known");
    assert_eq!(at.layer, Layer::User);
    assert!(err.to_string().contains("user.toml:4"), "{err}");
}

#[test]
fn unknown_role_field_is_an_error() {
    let dir = scratch("role-typo");
    write(&local_file(&dir), "[roles.main]\nbackup = \"utility\"\n");
    let err = load(&dir).expect_err("unknown field");
    assert_eq!(err.key(), Some(KeyPath::new(["roles", "main", "backup"])));
    assert_eq!(err.location().map(|at| at.layer), Some(Layer::Local));
}

#[test]
fn shipped_defaults_load_cleanly() {
    let dir = scratch("shipped-defaults");
    let config = Loader::new()
        .defaults(builtin_table().expect("built-in data parses"))
        .project_root(&dir)
        .load()
        .expect("config loads");
    let roles = load_roles(&config).expect("built-in roles load");
    assert!(roles.warnings.is_empty(), "{:?}", roles.warnings);
    for id in BUILTIN_ROLES {
        assert!(roles.input.roles.contains_key(*id), "missing role {id}");
    }
    assert_ne!(roles.input.priority.global, Vec::<ProviderId>::new());
}
