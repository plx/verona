//! Which agent file wins when several have one name (#1370), and the models that
//! short names stand for (#1371).

use super::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn the_closest_file_of_one_kind_wins_and_any_verona_file_beats_a_claude_one() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("repo");
    let cwd = project.join("crates/tool");
    let layout = StorageLayout::under_home(root.join("verona"));
    fs::create_dir_all(project.join(".git")).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    // Adds one more file with the name, and returns the places in the order
    // that they load in. The user's own Claude directory is not a fixture, so
    // leave out what it holds.
    let add = |agents: &Path, place: &str| {
        fs::create_dir_all(agents).unwrap();
        let name = if agents.ends_with(".claude/agents") {
            "name: review\n"
        } else {
            ""
        };
        let text = format!("---\n{name}description: 'fixture: {place}'\n---\nReview.");
        fs::write(agents.join("review.md"), text).unwrap();
        let tools = ToolRegistry::new();
        let cwd = cwd.clone().try_into().unwrap();
        let files =
            ProjectFiles::new(&cwd, &verona_core::scheduler::SchedulerConfig::default()).unwrap();
        load(&layout, &cwd, &files, true, &tools, BTreeMap::new())
            .unwrap()
            .into_iter()
            .filter_map(|agent| {
                let place = agent.metadata.description.strip_prefix("fixture: ")?;
                Some(place.to_owned())
            })
            .collect::<Vec<_>>()
    };
    // Add the files from the one that loads last to the one that loads first.
    let mut expected = Vec::new();
    for (agents, place) in [
        (layout.config_dir().join("agents"), "user"),
        (project.join(".claude/agents"), "Claude, root"),
        (project.join("crates/.claude/agents"), "Claude, between"),
        (cwd.join(".claude/agents"), "Claude, closest"),
        (project.join(".verona/agents"), "Verona, root"),
        (project.join("crates/.verona/agents"), "Verona, between"),
        (cwd.join(".verona/agents"), "Verona, closest"),
    ] {
        expected.insert(0, place.to_owned());
        assert_eq!(add(&agents, place), expected);
    }
}

#[test]
fn a_short_name_gives_the_same_pin_as_a_full_id_and_an_override_file_can_choose_it() {
    use verona_catalog::{overrides::Overrides, snapshot::bundled};
    let pin = |overrides: &str, name: &str| {
        let overrides = Overrides::from_json(overrides).unwrap();
        let sources = Sources {
            models: aliases(&overrides.apply(&bundled().unwrap()).unwrap().catalog),
            ..Sources::default()
        };
        let text = format!("---\nname: a\ndescription: Test.\nmodel: {name}\n---\nWork.");
        let agent = claude::agent(Path::new("a.md"), &text, &sources);
        agent.map(|imported| imported.value.metadata.model).ok()
    };
    let same = |overrides: &str, name: &str, id: &str| {
        let found = pin(overrides, name);
        assert!(matches!(found, Some(Some(_))), "{name}");
        assert_eq!(found, pin("{}", id), "{name}");
    };
    same("{}", "opus", "claude-opus-5-6");
    let chosen = r#"{"anthropic":{"models":{"claude-opus-5-5":{"aliases":["opus","mine"]}}}}"#;
    same(chosen, "opus", "claude-opus-5-5");
    same(chosen, "mine", "claude-opus-5-5");
    same(chosen, "sonnet", "claude-sonnet-5-6");
    // Only a Claude model of Anthropic has a short name.
    let other = r#"{"openai":{"models":{"gpt-5":{"aliases":["mine"]}}}}"#;
    for name in ["mine", "gpt", "gpt-5"] {
        assert_eq!(pin(other, name), None, "{name}");
    }
}
