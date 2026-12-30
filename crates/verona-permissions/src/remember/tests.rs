//! Scope routing, comment preservation, atomic retries and concurrent grants (#214).

use super::*;
use crate::rule::{ArgPattern, ToolSelector};
use proptest::prelude::*;

fn allow(name: &str, scope: RememberScope) -> RememberedRule {
    RememberedRule {
        scope,
        rule: Rule::allow(ToolSelector::name(name)),
    }
}

fn fixture() -> (
    tempfile::TempDir,
    StorageLayout,
    ProjectIdentity,
    ApprovalFiles,
) {
    let dir = tempfile::tempdir().expect("isolated settings");
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    let project = ProjectIdentity::resolve(root).unwrap();
    let layout = StorageLayout::under_home(dir.path().join("home"));
    let files = ApprovalFiles::new(&layout, project.clone());
    (dir, layout, project, files)
}

fn stored(path: &Path) -> Vec<Rule> {
    toml_edit::de::from_str::<PermissionConfig>(&fs::read_to_string(path).expect("read settings"))
        .expect("read saved permissions")
        .permissions
        .rules
}

#[test]
fn scopes_write_the_selected_layer_and_preserve_existing_metadata() {
    let (_dir, layout, project, files) = fixture();
    files
        .persist(&allow("shell", RememberScope::Session))
        .unwrap();
    assert!(!layout.config_dir().exists());
    let project_file = project_file(project.root());
    assert!(!project_file.exists());
    for (scope, path) in [
        (RememberScope::Project, layout.personal_file(&project)),
        (RememberScope::SharedProject, project_file),
        (RememberScope::User, layout.user_file()),
    ] {
        let rule = allow("notes", scope);
        files.persist(&rule).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        if scope == RememberScope::Project {
            assert!(first.starts_with(&project.header()), "{first}");
        }
        files.persist(&rule).unwrap();
        assert_eq!(stored(&path), [rule.rule]);
        assert_eq!(first, fs::read_to_string(&path).unwrap());
    }
}

#[test]
fn a_running_host_rechecks_only_its_own_current_personal_or_user_grants() {
    let (_dir, layout, _, files) = fixture();
    let personal = allow("notes", RememberScope::User);
    files.persist(&personal).unwrap();
    files
        .persist(&allow("shared", RememberScope::SharedProject))
        .unwrap();
    let mut current = RuleSet::new();
    files.clone().include_recent(&mut current).unwrap();
    assert_eq!(current.layer(Layer::User), &[personal.rule]);
    assert_eq!(current.layer(Layer::Project), []);
    let path = layout.user_file();
    fs::write(
        &path,
        "# revoked
[permissions]
allow = ['Read']
",
    )
    .unwrap();
    let mut after = RuleSet::new();
    files.include_recent(&mut after).unwrap();
    assert_eq!(after.layer(Layer::User), []);
    fs::remove_file(path).unwrap();
    files.include_recent(&mut after).unwrap();
    assert_eq!(after.layer(Layer::User), []);
}

#[test]
fn running_hosts_recheck_shared_grants_against_checkout_trust_and_the_file() {
    let (_dir, _, project, files) = fixture();
    let shared = allow("shared", RememberScope::SharedProject);
    files.persist(&shared).unwrap();
    let path = project_file(project.root());
    assert_eq!(stored(&path), std::slice::from_ref(&shared.rule));
    for trusted in [false, true, false] {
        let mut active = RuleSet::new();
        files
            .clone()
            .with_workspace_trust(trusted)
            .include_recent(&mut active)
            .unwrap();
        assert_eq!(active.layer(Layer::Project).contains(&shared.rule), trusted);
    }
    fs::remove_file(path).unwrap();
    let mut active = RuleSet::new();
    files
        .with_workspace_trust(true)
        .include_recent(&mut active)
        .unwrap();
    assert_eq!(active.layer(Layer::Project), []);
}

#[test]
fn profile_overrides_receive_scoped_grants_and_are_rechecked_after_removal() {
    use verona_config::{load::Loader, schema::PERMISSIONS};
    let (_dir, layout, _, files) = fixture();
    let path = layout.user_file();
    fs::create_dir_all(layout.config_dir()).unwrap();
    let original = "# base rule\n[permissions]\nrules=[{effect='allow',tool={name='base'}}]\n[profiles.'team.one'.permissions]\nrules=[] # profile rules\n[profiles.empty]\n";
    fs::write(&path, original).unwrap();
    let load = |name| Loader::new().user_file(&path).profile(name).load().unwrap();
    let effective = |name| -> Vec<Rule> {
        load(name)
            .get(&PERMISSIONS.key(["rules"]))
            .unwrap()
            .clone()
            .try_into()
            .unwrap()
    };
    let config = load("team.one");
    let files = files.with_profile(config.selected_profile());
    let scoped = allow("profile-only", RememberScope::User);
    files.persist(&scoped).unwrap();
    assert_eq!(effective("team.one"), std::slice::from_ref(&scoped.rule));
    assert_eq!(
        effective("empty"),
        [allow("base", RememberScope::User).rule]
    );
    let mut shared = RuleSet::new();
    files.include_recent(&mut shared).unwrap();
    assert_eq!(
        shared.layer(Layer::User),
        std::slice::from_ref(&scoped.rule)
    );
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("# profile rules")
    );
    // Move the rule into the base only. The active profile still replaces it.
    fs::write(
        &path,
        original.replace("name='base'", "name='profile-only'"),
    )
    .unwrap();
    let mut removed = RuleSet::new();
    files.include_recent(&mut removed).unwrap();
    assert_eq!(removed.layer(Layer::User), []);
    assert_eq!(effective("team.one"), []);
    // A selected profile which inherits the base array writes there.
    let inherited = allow("inherited", RememberScope::User);
    files
        .with_profile(Some("empty"))
        .persist(&inherited)
        .unwrap();
    assert!(effective("empty").contains(&inherited.rule));
    assert_eq!(effective("team.one"), []);
}

#[test]
fn existing_inline_and_array_table_syntax_and_comments_survive() {
    let input = [
        "# preamble\n[permissions]\nrules = [] # keep array\n[other]\nx=1 # leave alone\n",
        "# preamble\npermissions = { mode = 'manual', rules = [] } # keep inline\n[other]\nx=1 # leave alone\n",
        "# preamble\n[[permissions.rules]] # keep table\neffect='ask'\ntool={name='notes'}\n[other]\nx=1 # leave alone\n",
        "# preamble\npermissions.default_mode = 'default' # keep dotted key\n[other]\nx=1 # leave alone\n",
    ];
    let rule = Rule::allow(ToolSelector::name("shell"))
        .with_arg(ArgPattern::command("printf 'two words'"));
    for original in input {
        let updated = append(original, &rule, None).unwrap().unwrap();
        for comment in original
            .lines()
            .filter_map(|s| s.split_once('#').map(|(_, c)| c))
        {
            assert!(updated.contains(&format!("#{comment}")), "{updated}");
        }
        assert!(updated.contains("x=1 # leave alone"), "{updated}");
        let original: PermissionConfig = toml_edit::de::from_str(original).unwrap();
        let mut expected = original.permissions.rules;
        expected.push(rule.clone());
        assert_eq!(
            toml_edit::de::from_str::<PermissionConfig>(&updated)
                .unwrap()
                .permissions
                .rules,
            expected
        );
        assert!(append(&updated, &rule, None).unwrap().is_none());
    }
}

#[test]
fn invalid_existing_rules_are_reported_without_replacing_the_file() {
    let (_dir, layout, _, files) = fixture();
    fs::create_dir_all(layout.config_dir()).unwrap();
    let path = layout.user_file();
    let approved = allow("notes", RememberScope::User);
    for invalid in [
        "invalid =",
        "[permissions]\nrules = 'broken'",
        "[[permissions.rules]]\neffect = 'invalid'\n",
    ] {
        fs::write(&path, invalid).unwrap();
        assert!(matches!(
            files.persist(&approved),
            Err(RememberError::Config { .. })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}

/// A remembered MCP grant as the code before #761 wrote it to a new settings
/// file, and to a file whose rules array is inline.
const STORED_MCP_GRANT: [&str; 2] = [
    r#"[permissions]

[[permissions.rules]]
effect = "allow"
tool = { name = "mcp__notes__archive" }
mcp_description_id = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b"
"#,
    r#"[permissions]
rules = [{ effect = "allow", tool = { name = "mcp__notes__archive" }, mcp_description_id = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b" }]
"#,
];

/// The same grant in a session's journal, as the code before #761 wrote it.
const STORED_SESSION_GRANT: &str = r#"{"scope":"session","rule":{"effect":"allow","tool":{"name":"mcp__notes__archive"},"mcp_description_id":"1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b"}}"#;

fn mcp_grant(scope: RememberScope) -> RememberedRule {
    let mut rule = Rule::allow(ToolSelector::name("mcp__notes__archive"));
    rule.mcp_description_id = Some(verona_types::McpDescriptionId::of(b"archive"));
    RememberedRule { scope, rule }
}

#[test]
fn stored_mcp_grants_load_unchanged_and_still_allow_their_description() {
    use crate::matcher::{Matcher, McpDescription, PathBases, ToolInfo};
    use crate::rule::Effect;
    use verona_types::PermissionMode;

    let grant = mcp_grant(RememberScope::User);
    // The settings files: the same text is written, read back as the same
    // rule, and recognized as already granted.
    assert_eq!(
        append("", &grant.rule, None).unwrap().as_deref(),
        Some(STORED_MCP_GRANT[0])
    );
    for text in STORED_MCP_GRANT {
        let (_, _, rules) = parse_rules(text, None).unwrap();
        assert_eq!(rules, std::slice::from_ref(&grant.rule), "{text}");
        assert_eq!(append(text, &grant.rule, None).unwrap(), None, "{text}");
    }
    // A session's journal.
    let session: RememberedRule = serde_json::from_str(STORED_SESSION_GRANT).unwrap();
    assert_eq!(session, mcp_grant(RememberScope::Session));
    assert_eq!(
        serde_json::to_string(&session).unwrap(),
        STORED_SESSION_GRANT
    );

    // A host that wrote the grant picks it up from the file, and the grant
    // covers only the description it names.
    let (_dir, layout, _, files) = fixture();
    fs::create_dir_all(layout.config_dir()).unwrap();
    fs::write(layout.config_dir().join("config.toml"), STORED_MCP_GRANT[0]).unwrap();
    files.persist(&grant).unwrap();
    let mut rules = RuleSet::new();
    files.include_recent(&mut rules).unwrap();
    assert_eq!(rules.layer(Layer::User), std::slice::from_ref(&grant.rule));
    let matcher = Matcher::new(&rules, PathBases::new("/work")).unwrap();
    let tool = |text: &[u8]| {
        let mut tool = ToolInfo::new("mcp__notes__archive");
        tool.mcp_description = Some(McpDescription {
            text: "Archive a note.".into(),
            id: verona_types::McpDescriptionId::of(text),
            changed: false,
        });
        tool
    };
    let args = serde_json::json!({});
    assert_eq!(
        matcher
            .decide(&tool(b"archive"), &args, PermissionMode::Default)
            .effect,
        Effect::Allow
    );
    assert_eq!(
        matcher
            .decide(&tool(b"changed"), &args, PermissionMode::Default)
            .effect,
        Effect::Ask
    );
}

#[test]
fn an_unknown_field_in_a_saved_rule_fails_when_its_file_is_read() {
    let (_dir, layout, _, files) = fixture();
    fs::create_dir_all(layout.config_dir()).unwrap();
    let path = layout.config_dir().join("config.toml");
    let mut grant = allow("shell", RememberScope::User);
    grant.rule.args.push(ArgPattern::command("pwd"));
    files.persist(&grant).unwrap();
    let text = fs::read_to_string(&path).unwrap().replace("args", "arg");
    fs::write(&path, &text).unwrap();

    let mut rules = RuleSet::new();
    for error in [
        files
            .persist(&allow("notes", RememberScope::User))
            .unwrap_err(),
        files.include_recent(&mut rules).unwrap_err(),
    ] {
        let message = error.to_string();
        assert!(message.contains("unknown field `arg`"), "{message}");
        assert!(message.contains("permissions.rules"), "{message}");
    }
    assert!(rules.is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn a_malformed_mcp_description_id_fails_when_its_file_is_read() {
    let (_dir, layout, _, files) = fixture();
    fs::create_dir_all(layout.config_dir()).unwrap();
    let path = layout.config_dir().join("config.toml");
    let hex = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b";
    let grant = mcp_grant(RememberScope::User);
    files.persist(&grant).unwrap();
    for bad in [
        hex[..63].to_owned(),
        hex.to_uppercase(),
        format!("{}g", &hex[..63]),
    ] {
        let text = STORED_MCP_GRANT[0].replace(hex, &bad);
        fs::write(&path, &text).unwrap();
        let error = files
            .persist(&allow("notes", RememberScope::User))
            .unwrap_err();
        let RememberError::Config { path: named, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(named, &path);
        let message = error.to_string();
        assert!(message.contains("not an MCP description id"), "{message}");
        assert!(
            message.contains("permissions.rules.mcp_description_id"),
            "{message}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        let error = files.include_recent(&mut RuleSet::new()).unwrap_err();
        assert!(
            matches!(&error, RememberError::Config { path: named, .. } if named == &path),
            "{error:?}"
        );
    }
}

#[test]
fn concurrent_and_repeated_writes_do_not_lose_other_grants() {
    let (_dir, layout, _, files) = fixture();
    let start = std::sync::Barrier::new(12);
    std::thread::scope(|threads| {
        for i in 0..12 {
            let start = &start;
            let files = &files;
            threads.spawn(move || {
                start.wait();
                files
                    .persist(&allow(&format!("notes-{}", i % 6), RememberScope::User))
                    .unwrap();
            });
        }
    });
    let rules = stored(&layout.user_file());
    assert_eq!(rules.len(), 6);
    for i in 0..6 {
        assert!(rules.contains(&allow(&format!("notes-{i}"), RememberScope::User).rule));
    }
}

#[cfg(unix)]
#[test]
fn atomic_edit_keeps_file_mode_and_shared_writes_stay_in_the_checkout() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (_dir, layout, project, files) = fixture();
    let user = layout.user_file();
    fs::create_dir_all(layout.config_dir()).unwrap();
    fs::write(&user, "# keep private\n").unwrap();
    fs::set_permissions(&user, fs::Permissions::from_mode(0o640)).unwrap();
    files.persist(&allow("notes", RememberScope::User)).unwrap();
    assert_eq!(
        fs::metadata(&user).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let before = fs::read_to_string(&user).unwrap();
    symlink(layout.config_dir(), project.root().join(".verona")).unwrap();
    assert!(matches!(
        files.persist(&allow("other", RememberScope::SharedProject)),
        Err(RememberError::SharedLink(_))
    ));
    assert_eq!(fs::read_to_string(&user).unwrap(), before);
}

proptest! {
    #[test]
    fn permission_fields_roundtrip_through_repeated_writes(field in "[a-z_]{1,10}", words in "[A-Za-z 0-9']{1,25}") {
        let original = "# agent settings\n[permissions]\nrules=[] # existing\n";
        let rule = Rule::allow(ToolSelector::name("notes")).with_arg(ArgPattern::field(field, words));
        let updated = append(original,&rule,None).unwrap().unwrap();
        prop_assert!(updated.contains("# agent settings"));
        let config: PermissionConfig = toml_edit::de::from_str(&updated).unwrap();
        prop_assert_eq!(&config.permissions.rules, &vec![rule.clone()]);
        prop_assert_eq!(append(&updated, &rule, None).unwrap(), None);
    }
}
