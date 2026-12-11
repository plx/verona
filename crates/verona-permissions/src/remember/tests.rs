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
        (RememberScope::User, layout.config_dir().join("config.toml")),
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
    let path = layout.config_dir().join("config.toml");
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
    assert!(active.layer(Layer::Project).is_empty());
}

#[test]
fn profile_overrides_receive_scoped_grants_and_are_rechecked_after_removal() {
    use verona_config::{layer::KeyPath, load::Loader};
    let (_dir, layout, _, files) = fixture();
    let path = layout.config_dir().join("config.toml");
    fs::create_dir_all(layout.config_dir()).unwrap();
    let original = "# base rule\n[permissions]\nrules=[{effect='allow',tool={name='base'}}]\n[profiles.'team.one'.permissions]\nrules=[] # profile rules\n[profiles.empty]\n";
    fs::write(&path, original).unwrap();
    let load = |name| Loader::new().user_file(&path).profile(name).load().unwrap();
    let effective = |name| -> Vec<Rule> {
        load(name)
            .get(&KeyPath::new(["permissions", "rules"]))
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
    let path = layout.config_dir().join("config.toml");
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
    let rules = stored(&layout.config_dir().join("config.toml"));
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
    let user = layout.config_dir().join("config.toml");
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
