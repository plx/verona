//! Discovery, allow-list and keyless model resolution for named agents (#209, #1370).

use proptest::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};
use tempfile::tempdir;
use verona_commands::{
    agent::Agent,
    claude::{self, Sources},
    discover::{Cause, Origin, discover_agents},
};
use verona_config::paths::StorageLayout;
use verona_roles::{
    prefs::{ProviderPreferences, RolePreference, SessionOverride},
    resolve::ResolverInput,
    role::RoleDef,
};

fn definition(extra: &str) -> String {
    format!("---\ndescription: Review code.\n{extra}---\nKeep the review focused.\n")
}

#[test]
fn listed_profiles_resolve_their_own_roles_and_pins_without_modifying_the_parent() {
    let temp = tempdir().unwrap();
    let project = temp.path().join("project");
    let layout = StorageLayout::under_home(temp.path().join("home"));
    let local = project.join(".verona/agents");
    let user = layout.config_dir().join("agents");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&user).unwrap();
    fs::write(
        local.join("review.md"),
        definition("role: reviewer\ntools: [read, grep]\n"),
    )
    .unwrap();
    fs::write(
        user.join("review.md"),
        definition("role: reviewer\nmodel: {provider: alt, model: pinned}\ntools: []\n"),
    )
    .unwrap();
    fs::write(
        user.join("base.md"),
        definition("inherit_overrides: false\n"),
    )
    .unwrap();
    fs::write(local.join("empty.md"), "---\ndescription: x\n---\n").unwrap();
    let found = discover_agents(&layout, &project, std::slice::from_ref(&project));
    assert_eq!(found.problems.len(), 1);
    assert_eq!(found.problems[0].path, local.join("empty.md"));
    let mut input = ResolverInput::default();
    for role in ["child", "reviewer"] {
        input.roles.insert(role.into(), RoleDef::default());
        input
            .overrides
            .insert(role.into(), SessionOverride::new("acme", "parent-model"));
    }
    input.providers.insert(
        "acme".into(),
        ProviderPreferences {
            default: Some(RolePreference::new("ordinary")),
            ..Default::default()
        },
    );
    input.priority.global.push("acme".into());
    let available = BTreeSet::from(["acme".into(), "alt".into()]);
    let models = BTreeMap::new();
    let mut results = Vec::new();
    for profile in &found.agents {
        let choice = profile.agent.resolve(&input, &available, &models).unwrap();
        results.push((
            profile.origin,
            profile.agent.name.as_str(),
            choice.role.to_string(),
            choice.model.to_string(),
        ));
        assert_eq!(profile.agent.prompt, "Keep the review focused.\n");
    }
    assert_eq!(
        results,
        [
            (
                Origin::Project,
                "review",
                "reviewer".into(),
                "parent-model".into()
            ),
            (Origin::User, "base", "child".into(), "ordinary".into()),
            (Origin::User, "review", "reviewer".into(), "pinned".into())
        ]
    );
    assert!(found.agents[0].agent.allows_tool("read"));
    assert!(!found.agents[0].agent.allows_tool("write"));
    assert!(found.agents[1].agent.allows_tool("write"));
    assert!(!found.agents[2].agent.allows_tool("read"));
    assert_eq!(input.overrides["reviewer"].model.as_str(), "parent-model");
}

#[test]
fn directories_are_searched_in_the_order_given_with_the_project_as_their_boundary() {
    let temp = tempdir().unwrap();
    let project = temp.path().join("project");
    let nested = project.join("crates/tool");
    let layout = StorageLayout::under_home(temp.path().join("home"));
    let write = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, definition("name: review\n")).unwrap();
        path.to_owned()
    };
    // A Verona profile has no field `name`, so each of its files is a problem.
    let native = [&nested, &project].map(|dir| write(&dir.join(".verona/agents/a.md")));
    let imported = [&nested, &project].map(|dir| write(&dir.join(".claude/agents/a.md")));
    let sources = Sources::default();
    let find = |directories: &[_]| {
        let found = discover_agents(&layout, &project, directories);
        assert!(found.agents.is_empty());
        let report = claude::discover_agents(&project, directories, None, &sources);
        assert!(report.problems.is_empty());
        (
            found.problems.into_iter().map(|p| p.path).collect(),
            report.definitions.into_iter().map(|d| d.path).collect(),
        )
    };
    let found: (Vec<_>, Vec<_>) = find(&[nested.clone(), project.clone()]);
    assert_eq!(found, (native.to_vec(), imported.to_vec()));
    let found: (Vec<_>, Vec<_>) = find(std::slice::from_ref(&nested));
    assert_eq!(found, (native[..1].to_vec(), imported[..1].to_vec()));
}

#[cfg(unix)]
#[test]
fn a_link_in_a_nested_directory_must_stay_inside_the_project() {
    let temp = tempdir().unwrap();
    let project = temp.path().join("project");
    let nested = project.join("crates/tool");
    let layout = StorageLayout::under_home(temp.path().join("home"));
    let agents = nested.join(".verona/agents");
    fs::create_dir_all(&agents).unwrap();
    for (target, link) in [(&project, "inside.md"), (&temp.path().into(), "outside.md")] {
        let target = target.join("shared.md");
        fs::write(&target, definition("")).unwrap();
        std::os::unix::fs::symlink(target, agents.join(link)).unwrap();
    }
    let found = discover_agents(&layout, &project, &[nested]);
    let names: Vec<_> = found.agents.iter().map(|a| a.agent.name.as_str()).collect();
    assert_eq!(names, ["inside"]);
    assert_eq!(found.problems.len(), 1);
    assert_eq!(found.problems[0].path, agents.join("outside.md"));
    assert!(matches!(found.problems[0].cause, Cause::Outside));
}

#[test]
fn rejects_misspelled_policies_and_unservable_pins_have_resolver_errors() {
    for extra in [
        "tool: [read]\n",
        "tools: [' ']\n",
        "model: {model: x}\n",
        "model: {model: x, provider: ''}\n",
    ] {
        assert!(
            Agent::parse(Path::new("a.md"), &definition(extra)).is_err(),
            "{extra}"
        );
    }
    let pin = Agent::parse(
        Path::new("a.md"),
        &definition("model: {provider: offline, model: x}\n"),
    )
    .unwrap();
    let mut parent = ResolverInput::default();
    parent.roles.insert("child".into(), RoleDef::default());
    assert!(
        pin.resolve(&parent, &BTreeSet::new(), &BTreeMap::new())
            .is_err()
    );
}

proptest! {
    #[test]
    fn exact_tool_allow_list_is_preserved_in_discovery(
        tools in proptest::collection::btree_set("[a-z_]{1,12}", 0..12), probe in "[a-z_]{1,12}"
    ) {
        let extra = format!("tools: {}\n",serde_json::to_string(&tools).unwrap());
        let profile = Agent::parse(Path::new("test.md"), &definition(&extra)).unwrap();
        for tool in &tools { prop_assert!(profile.allows_tool(tool)); }
        prop_assert_eq!(profile.allows_tool(&probe),tools.contains(&probe));
    }
}
